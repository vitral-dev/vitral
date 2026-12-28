// The three backends the shared suites run against: Better Auth (structural fake), Vitral
// direct and Vitral through the auth proxy (both on the fake engine). Scenarios branch on
// `client.capabilities`, never on the harness name. Not a test file.
import { memoryStorage } from "../../../client/auth/storage";
import type { AuthClient } from "../src/core/client";
import { createBetterAuthAdapter } from "../src/adapters/better-auth";
import { createVitralAdapter, memoryPendingStore, type PendingStore } from "../src/adapters/vitral";
import { createVitralAuth, createVitralProxyAuth, type VitralAuthClient } from "../src/vitral/auth-client";
import { BA_BACKUP_CODES, BA_OTP_LENGTH, BA_TOTP, fakeBetterAuth } from "./fakes/better-auth";
import { FAKE_BACKUP_CODES, FAKE_TOTP, fakeVitralEngine } from "./fakes/vitral-engine";

export type EmailKind = "verify" | "recovery" | "otp" | "magic";

export interface Harness {
  readonly name: string;
  readonly client: AuthClient;
  /** A password that passes the backend's policy. */
  readonly password: string;
  readonly totp: string;
  readonly backupCodes: readonly string[];
  seedUser(u: { email: string; password: string; mfa?: boolean; disabled?: boolean }): void;
  /**
   * What the user does with the last email of that kind: a code backend returns the code to
   * type (null if nothing was mailed); a link backend "clicks" it and returns `{ link }` with
   * what the link carries.
   */
  lastEmail(email: string, kind: EmailKind): { code: string } | { link: Record<string, string> } | null;
  injectRateLimit(seconds: number): void;
  /** The next backend call fails before reaching the server. */
  injectNetwork(): void;
  /** The next backend call answers 200 with something that is not the expected shape. */
  injectGarbage(): void;
  /** How many calls went to the password sign-in endpoint. */
  signInCalls(): number;
  /** How many calls went to the OAuth callback endpoint (0 when the backend has none). */
  oauthCallbackCalls(): number;
  dispose(): void;
}

export const SECRET_PASSWORD = "Test-Password-9";

function failingFetch(inner: typeof fetch) {
  const state = { network: 0, garbage: 0 };
  const f = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input instanceof Request ? input.url : input)).pathname;
    if (!path.endsWith("/auth/token/refresh")) {
      if (state.network > 0) {
        state.network -= 1;
        throw new TypeError("fetch failed");
      }
      if (state.garbage > 0) {
        state.garbage -= 1;
        return new Response("<html>not json</html>", { status: 200 });
      }
    }
    return inner(input, init);
  }) as typeof fetch;
  return { fetch: f, state };
}

function vitralHarness(name: string, proxy: boolean, store?: PendingStore): Harness & { auth: VitralAuthClient; engine: ReturnType<typeof fakeVitralEngine>; pending: PendingStore } {
  const engine = fakeVitralEngine(proxy ? { proxyBasePath: "/api/vitral-auth" } : {});
  const wrapped = failingFetch(engine.fetch);
  const auth = proxy
    ? createVitralProxyAuth({
        url: "http://vitral.test",
        basePath: "/api/vitral-auth",
        origin: "https://app.test",
        fetch: wrapped.fetch,
        locks: null,
        leaseStorage: memoryStorage(),
        browser: true,
        sync: false,
        autoRefresh: false,
      })
    : createVitralAuth({ url: "http://vitral.test", fetch: wrapped.fetch, storage: "memory", locks: null, sync: false, autoRefresh: false });
  const pending = store ?? memoryPendingStore();
  const client = createVitralAdapter({ auth, methods: ["password", "magic", "otp", "google", "github", "claude", "totp"], pending });
  return {
    name,
    client,
    auth,
    engine,
    pending,
    password: SECRET_PASSWORD,
    totp: FAKE_TOTP,
    backupCodes: FAKE_BACKUP_CODES,
    seedUser: (u) => {
      engine.seedUser(u);
    },
    lastEmail(email, kind) {
      const engineKind = kind === "verify" ? "verify_email" : kind;
      const found = engine.lastCode(email, engineKind);
      if (!found) return null;
      return kind === "magic" ? { link: { id: found.id, code: found.code } } : { code: found.code };
    },
    injectRateLimit: (seconds) => engine.inject({ status: 429, error: "too many attempts", retryAfter: seconds }),
    injectNetwork: () => {
      wrapped.state.network += 1;
    },
    injectGarbage: () => {
      wrapped.state.garbage += 1;
    },
    signInCalls: () => engine.requests.filter((r) => r === "POST /auth/password/sign-in").length,
    oauthCallbackCalls: () => engine.requests.filter((r) => /^POST \/auth\/oauth\/\w+\/callback$/.test(r)).length,
    dispose: () => auth.dispose(),
  };
}

export function vitralDirectHarness(store?: PendingStore) {
  return vitralHarness("vitral-direct", false, store);
}

export function vitralProxyHarness(store?: PendingStore) {
  return vitralHarness("vitral-proxy", true, store);
}

export function betterAuthHarness(): Harness & { fake: ReturnType<typeof fakeBetterAuth> } {
  const fake = fakeBetterAuth();
  let garbage = 0;
  // Garbage: the next method resolves to something that is not a BAResult.
  const client = createBetterAuthAdapter(
    new Proxy(fake.client, {
      get(target, prop, receiver) {
        const value = Reflect.get(target, prop, receiver);
        if (garbage > 0 && typeof value === "function") {
          return (...args: unknown[]) => {
            garbage -= 1;
            void args;
            return Promise.resolve("<html>not json</html>");
          };
        }
        if (garbage > 0 && value && typeof value === "object") {
          return new Proxy(value, {
            get(t, p) {
              const v = Reflect.get(t, p);
              if (typeof v !== "function") return v;
              return () => {
                garbage -= 1;
                return Promise.resolve(null);
              };
            },
          });
        }
        return value;
      },
    }),
    { providers: ["google", "github"], otpLength: BA_OTP_LENGTH, callbackURL: "https://app.test/after" },
  );
  return {
    name: "better-auth",
    client,
    fake,
    password: SECRET_PASSWORD,
    totp: BA_TOTP,
    backupCodes: BA_BACKUP_CODES,
    seedUser: (u) => fake.seedUser({ email: u.email, password: u.password, mfa: u.mfa, banned: u.disabled }),
    lastEmail(email, kind) {
      const baKind = kind === "recovery" ? "reset" : kind;
      const found = fake.lastMail(email, baKind);
      if (!found) return null;
      if (kind === "otp") return { code: found.token };
      if (kind === "verify") fake.clickVerify(email);
      return { link: { token: found.token } };
    },
    injectRateLimit: (seconds) => fake.inject({ status: 429, code: "RATE_LIMITED", retryAfter: seconds }),
    injectNetwork: () => fake.throwNext(),
    injectGarbage: () => {
      garbage += 1;
    },
    signInCalls: () => fake.calls.filter((c) => c === "signIn.email").length,
    oauthCallbackCalls: () => 0,
    dispose: () => undefined,
  };
}

export const HARNESSES: readonly { name: string; make: () => Harness }[] = [
  { name: "better-auth", make: betterAuthHarness },
  { name: "vitral-direct", make: () => vitralDirectHarness() },
  { name: "vitral-proxy", make: () => vitralProxyHarness() },
];
