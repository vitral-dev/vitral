// Fakes shared by the `client/auth` tests. Not a test file.
// Nothing here touches `globalThis`: everything is injected.
import { expect } from "bun:test";
import { createVitralAuth, type VitralAuthClient, type VitralAuthOptions } from "../auth";
import type { AuthEnv } from "../env";
import type { LockManagerLike } from "../lock";
import type { TokenStorage } from "../storage";
import { broadcastSync } from "../sync";

export const URL_BASE = "http://vitral.test";
export const NAMESPACE = "vitral-auth:v1:http://vitral.test";
export const PASSWORD = "test-password-1";

// ── clock ──────────────────────────────────────────────────────────────────

/**
 * Manual `now` and real timers. Seeded `random`. By default it starts one year after the real
 * `Date.now()`: `VitralClient` looks at the real clock and must see the fake tokens as valid,
 * whatever date the tests run on.
 */
export function manualEnv(start = Date.now() + 365 * 86_400_000, seed = 7): AuthEnv & { advance(ms: number): void; set(ms: number): void } {
  let t = start;
  let s = seed >>> 0;
  return {
    now: () => t,
    random: () => {
      s = (s + 0x6d2b79f5) >>> 0;
      let r = Math.imul(s ^ (s >>> 15), 1 | s);
      r = (r + Math.imul(r ^ (r >>> 7), 61 | r)) ^ r;
      return ((r ^ (r >>> 14)) >>> 0) / 4294967296;
    },
    setTimeout: ((fn: () => void, ms?: number) => setTimeout(fn, ms)) as unknown as typeof setTimeout,
    clearTimeout: ((id: ReturnType<typeof setTimeout>) => clearTimeout(id)) as unknown as typeof clearTimeout,
    advance(ms) {
      t += ms;
    },
    set(ms) {
      t = ms;
    },
  };
}

// ── unsigned JWT ───────────────────────────────────────────────────────────

export function b64url(value: unknown): string {
  const bytes = new TextEncoder().encode(JSON.stringify(value));
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text).replace(/=+$/, "").replace(/\+/g, "-").replace(/\//g, "_");
}

export function unsignedJwt(claims: Record<string, unknown>): string {
  return `${b64url({ alg: "none", typ: "JWT" })}.${b64url(claims)}.signature`;
}

// ── fake engine ────────────────────────────────────────────────────────────

type TokenRow = { sid: string; state: "issued" | "redeemed" | "spent"; redeemedAt?: number; successor?: string };
type SessionRow = { userId: string; revoked: boolean; createdAt: number };
type PasskeyRow = { id: string; name: string; transports: string[]; createdAt: string; credentialId: string };
/** What `/auth/account` and the factor routes read and write for a user. */
type AccountRow = { totp: "pending" | "active" | null; passkeys: PasskeyRow[]; providers: string[] };

/** The only TOTP code the fake accepts, and its backup codes. */
export const TOTP_CODE = "123456";
export const TOTP_SECRET = "JBSWY3DPEHPK3PXP";
const RECENT_MS = 600_000;

/** What an injected fault does to the next call to `/auth/token/refresh`. */
export type RefreshFault =
  | "network" // throws before reaching the engine
  | "lost" // the engine processes it and the response is lost
  | number // answers with that status and `internal error` (or the `faultMessage` text)
  | ((presented: string) => Response | "network" | undefined);

export interface FakeEngineOptions {
  now: () => number;
  latencyMs?: number;
  graceMs?: number;
  ttlSec?: number;
  issuer?: string;
  /** These emails require MFA at sign-in. */
  mfaEmails?: string[];
  /** Lists sessions like an engine from before `device`, `lastSeenAt`, and `current`. */
  oldSessionList?: boolean;
}

function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });
}

/**
 * Refresh token state like the engine: `issued` → `redeemed` (grace: same successor) → reuse
 * outside the grace period or `spent` revokes the session. A deleted token is `invalid refresh`.
 */
export function fakeAuthEngine(o: FakeEngineOptions) {
  const graceMs = o.graceMs ?? 5000;
  const ttlSec = o.ttlSec ?? 300;
  const issuer = o.issuer ?? "vitral-fake";
  const sessions = new Map<string, SessionRow>();
  const tokens = new Map<string, TokenRow>();
  const accounts = new Map<string, AccountRow>();
  const ceremonies = new Map<string, { userId: string; kind: "register" | "step_up" }>();
  const faults: RefreshFault[] = [];
  let seq = 0;
  const stats = {
    refreshCalls: 0,
    /** Revocations due to reuse: the error the client must avoid. */
    revocations: 0,
    presentedSpent: 0,
    signOuts: 0,
    /** Every presented refresh token, in order. */
    presented: [] as string[],
    /** Access tokens used in `/auth/sign-out`. */
    signOutTokens: [] as string[],
    requests: [] as string[],
    /** Headers of each request (lowercase name, value), in order. */
    headers: [] as { method: string; path: string; headers: [string, string][] }[],
    /** JSON body of each POST, in order. */
    bodies: [] as { path: string; body: unknown }[],
    /** Every refresh token the engine has ever issued. */
    issuedRefresh: [] as string[],
  };
  let offline = false;
  let inactive = false;

  const newRefresh = () => {
    const token = `rt_${++seq}_${Math.floor(Math.random() * 1e9).toString(36)}`;
    stats.issuedRefresh.push(token);
    return token;
  };
  const access = (userId: string, sid: string, extra: Record<string, unknown> = {}) => {
    const iat = Math.floor(o.now() / 1000);
    return unsignedJwt({ iss: issuer, aud: "fake", sub: userId, sid, iat, exp: iat + ttlSec, ...extra });
  };

  function createSession(userId: string, extra: Record<string, unknown> = {}) {
    const sid = `s${++seq}`;
    sessions.set(sid, { userId, revoked: false, createdAt: o.now() });
    const refreshToken = newRefresh();
    tokens.set(refreshToken, { sid, state: "issued" });
    return { sid, accessToken: access(userId, sid, extra), refreshToken };
  }

  function revoke(sid: string, keep?: string): void {
    const session = sessions.get(sid);
    if (!session) return;
    session.revoked = true;
    for (const [token, row] of [...tokens]) if (row.sid === sid && token !== keep) tokens.delete(token);
  }

  function accountOf(userId: string): AccountRow {
    let row = accounts.get(userId);
    if (!row) accounts.set(userId, (row = { totp: null, passkeys: [], providers: [] }));
    return row;
  }

  function identity(req: Request): { userId: string; sid: string; recent: boolean } | Response {
    const header = req.headers.get("authorization") ?? "";
    if (!header.startsWith("Bearer ")) return json(401, { error: "token is required" });
    const token = header.slice(7);
    const parts = token.split(".");
    let claims: { sub?: string; sid?: string; exp?: number; auth_time?: number };
    try {
      claims = JSON.parse(atob(parts[1].replace(/-/g, "+").replace(/_/g, "/")));
    } catch {
      return json(401, { error: "invalid token" });
    }
    if (!claims.sub || !claims.sid || typeof claims.exp !== "number" || claims.exp * 1000 < o.now() - 60_000) {
      return json(401, { error: "invalid token" });
    }
    const session = sessions.get(claims.sid);
    if (!session || session.revoked) return json(401, { error: "NOT_LOGGED_IN" });
    const recent = o.now() - (claims.auth_time !== undefined ? claims.auth_time * 1000 : session.createdAt) <= RECENT_MS;
    return { userId: claims.sub, sid: claims.sid, recent };
  }

  /** The TOTP and passkey routes that need a bearer. `null`: the path is not one of them. */
  function factors(path: string, req: Request, body: Record<string, unknown> | null): Response | null {
    const isFactorCode = () => body?.code === TOTP_CODE || body?.backupCode === "backup-1";
    const stepUp = (who: { userId: string; sid: string }, amr: string) =>
      json(200, { accessToken: access(who.userId, who.sid, { amr: [amr], auth_time: Math.floor(o.now() / 1000) }) });
    const reauth = () => json(401, { error: "reauthentication required" });
    const known = /^\/auth\/(totp\/(enroll|enroll\/complete|backup\/regenerate|remove)|passkey\/(register\/(start|complete)|authenticate\/(start|complete)|list|rename|remove))$/;
    if (!known.test(path)) return null;
    const who = identity(req);
    if (who instanceof Response) return who;
    const account = accountOf(who.userId);
    switch (path.slice("/auth/".length)) {
      case "totp/enroll":
        if (!who.recent) return reauth();
        if (account.totp === "active") return json(409, { error: "a factor is already active" });
        account.totp = "pending";
        return json(200, { secret: TOTP_SECRET, otpauthUri: `otpauth://totp/fake:${who.userId}?secret=${TOTP_SECRET}` });
      case "totp/enroll/complete":
        if (!who.recent) return reauth();
        if (account.totp !== "pending" || body?.code !== TOTP_CODE) return json(400, { error: "invalid code" });
        account.totp = "active";
        return json(200, { backupCodes: ["backup-1", "backup-2"] });
      case "totp/backup/regenerate":
        if (account.totp !== "active" || body?.code !== TOTP_CODE) return json(400, { error: "invalid code" });
        return json(200, { backupCodes: ["backup-3", "backup-4"] });
      case "totp/remove":
        if (account.totp !== "active" || !isFactorCode()) return json(400, { error: "invalid code" });
        account.totp = null;
        return json(200, { ok: true });
      case "passkey/register/start": {
        if (!who.recent) return reauth();
        const id = `reg-${++seq}`;
        ceremonies.set(id, { userId: who.userId, kind: "register" });
        return json(200, { id, publicKey: { challenge: "Y2hhbGxlbmdl", user: { id: "dQ", name: who.userId, displayName: who.userId } } });
      }
      case "passkey/register/complete": {
        if (!who.recent) return reauth();
        const id = String(body?.id ?? "");
        const ceremony = ceremonies.get(id);
        if (ceremony?.kind !== "register" || ceremony.userId !== who.userId || !body?.credential) return json(400, { error: "invalid code" });
        ceremonies.delete(id);
        const name = typeof body.name === "string" ? body.name : "Passkey";
        const key = { id: `pk-${++seq}`, name, transports: ["internal"], createdAt: new Date(o.now()).toISOString(), credentialId: "Y3JlZA" };
        account.passkeys.push(key);
        return json(200, { id: key.id, name });
      }
      case "passkey/authenticate/start": {
        if (body?.stepUp !== true) return json(400, { error: "invalid json" });
        const id = `up-${++seq}`;
        ceremonies.set(id, { userId: who.userId, kind: "step_up" });
        return json(200, { id, publicKey: { challenge: "Y2hhbGxlbmdl", rpId: "app.test", allowCredentials: [] } });
      }
      case "passkey/authenticate/complete": {
        const id = String(body?.id ?? "");
        const ceremony = ceremonies.get(id);
        if (ceremony?.kind !== "step_up" || ceremony.userId !== who.userId || !body?.credential) return json(400, { error: "invalid code" });
        ceremonies.delete(id);
        return stepUp(who, "passkey");
      }
      case "passkey/list":
        return json(200, { passkeys: account.passkeys });
      case "passkey/rename": {
        const key = account.passkeys.find((k) => k.id === body?.id);
        if (!key || typeof body?.name !== "string") return json(400, { error: "invalid code" });
        key.name = body.name;
        return json(200, { id: key.id, name: key.name });
      }
      default: {
        if (!who.recent) return reauth();
        const at = account.passkeys.findIndex((k) => k.id === body?.id);
        if (at < 0) return json(400, { error: "invalid code" });
        account.passkeys.splice(at, 1);
        return json(200, { ok: true });
      }
    }
  }

  function refresh(presented: string): Response {
    const row = tokens.get(presented);
    if (!row) return json(401, { error: "invalid refresh" });
    const session = sessions.get(row.sid);
    if (!session) return json(401, { error: "invalid refresh" });
    if (session.revoked) return json(401, { error: "NOT_LOGGED_IN" });
    if (inactive) return json(401, { error: "session inactive" });
    if (row.state === "spent" || (row.state === "redeemed" && !(o.now() - (row.redeemedAt ?? 0) < graceMs))) {
      stats.presentedSpent += 1;
      stats.revocations += 1;
      row.state = "spent";
      revoke(row.sid, presented);
      return json(401, { error: "NOT_LOGGED_IN" });
    }
    if (row.state === "redeemed" && row.successor) {
      return json(200, { accessToken: access(session.userId, row.sid), refreshToken: row.successor });
    }
    const successor = newRefresh();
    row.state = "redeemed";
    row.redeemedAt = o.now();
    row.successor = successor;
    tokens.set(successor, { sid: row.sid, state: "issued" });
    return json(200, { accessToken: access(session.userId, row.sid), refreshToken: successor });
  }

  async function handle(req: Request): Promise<Response> {
    const url = new URL(req.url);
    const path = url.pathname;
    stats.requests.push(`${req.method} ${path}`);
    stats.headers.push({ method: req.method, path, headers: [...req.headers] });
    const body = req.method === "POST" ? ((await req.json().catch(() => null)) as Record<string, unknown> | null) : null;
    if (req.method === "POST") stats.bodies.push({ path, body });
    if (path === "/auth/token/refresh" && req.method === "POST") {
      const presented = typeof body?.refreshToken === "string" ? body.refreshToken : "";
      stats.refreshCalls += 1;
      stats.presented.push(presented);
      const fault = faults.shift();
      if (fault === "network") throw new TypeError("fetch failed");
      if (typeof fault === "number") return json(fault, { error: fault >= 500 ? "internal error" : "too many outstanding refresh tokens" });
      if (typeof fault === "function") {
        const out = fault(presented);
        if (out === "network") throw new TypeError("fetch failed");
        if (out) return out;
      }
      const res = refresh(presented);
      if (fault === "lost") throw new TypeError("fetch failed");
      return res;
    }
    if (path === "/auth/password/sign-in" && req.method === "POST") {
      const email = String(body?.email ?? "");
      if (body?.password !== PASSWORD) return json(401, { error: "incorrect email or password" });
      if (o.mfaEmails?.includes(email)) return json(200, { mfaRequired: true, id: `mfa-${email}`, mfaToken: "mfa_token_1" });
      const created = createSession(`u-${email}`);
      return json(200, { accessToken: created.accessToken, refreshToken: created.refreshToken });
    }
    if (path === "/auth/totp/verify" && req.method === "POST" && req.headers.has("authorization")) {
      // Step-up: with a bearer, only a new access token for the same session.
      const who = identity(req);
      if (who instanceof Response) return who;
      if (body?.code !== "123456") return json(400, { error: "invalid code" });
      return json(200, { accessToken: access(who.userId, who.sid, { amr: ["totp"], auth_time: Math.floor(o.now() / 1000) }) });
    }
    if (path === "/auth/totp/verify" && req.method === "POST") {
      const id = String(body?.id ?? "");
      if (!id.startsWith("mfa-") || body?.mfaToken !== "mfa_token_1" || body?.code !== "123456") {
        return json(400, { error: "invalid code" });
      }
      const created = createSession(`u-${id.slice(4)}`, { amr: ["pwd", "totp"], auth_time: Math.floor(o.now() / 1000) });
      return json(200, { accessToken: created.accessToken, refreshToken: created.refreshToken });
    }
    if (path === "/auth/sign-out" && req.method === "POST") {
      const who = identity(req);
      if (who instanceof Response) return who;
      stats.signOuts += 1;
      stats.signOutTokens.push((req.headers.get("authorization") ?? "").slice(7));
      revoke(who.sid);
      return json(200, { ok: true });
    }
    if (path === "/auth/account" && req.method === "GET") {
      const who = identity(req);
      if (who instanceof Response) return who;
      const account = accountOf(who.userId);
      return json(200, {
        userId: who.userId,
        email: who.userId.slice(2),
        emailVerified: true,
        hasPassword: true,
        totpEnabled: account.totp === "active",
        passkeyCount: account.passkeys.length,
        providers: account.providers,
      });
    }
    if (req.method === "POST") {
      const answer = factors(path, req, body);
      if (answer) return answer;
    }
    if (path === "/auth/sessions" && req.method === "GET") {
      const who = identity(req);
      if (who instanceof Response) return who;
      const list = [...sessions]
        .filter(([, s]) => s.userId === who.userId && !s.revoked)
        .map(([id, s]) => ({
          id,
          createdAt: new Date(s.createdAt).toISOString(),
          expiresAt: new Date(s.createdAt + 30 * 86_400_000).toISOString(),
          ...(o.oldSessionList
            ? {}
            : { lastSeenAt: new Date(s.createdAt + 1000).toISOString(), device: "Chrome on macOS", current: id === who.sid }),
        }));
      return json(200, { sessions: list });
    }
    if (path === "/auth/sessions/revoke" && req.method === "POST") {
      const who = identity(req);
      if (who instanceof Response) return who;
      const sid = String(body?.sessionId ?? "");
      const target = sessions.get(sid);
      if (!target || target.userId !== who.userId) return json(404, { error: "session not found" });
      revoke(sid);
      return json(200, { ok: true });
    }
    if (path === "/auth/sessions/revoke-others" && req.method === "POST") {
      const who = identity(req);
      if (who instanceof Response) return who;
      const others = [...sessions].filter(([id, s]) => id !== who.sid && s.userId === who.userId && !s.revoked);
      for (const [id] of others) revoke(id);
      return json(200, { ok: true, revoked: others.length });
    }
    return json(404, { error: "does not exist" });
  }

  const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const req = new Request(input, init);
    if (o.latencyMs) await Bun.sleep(o.latencyMs);
    if (offline) throw new TypeError("fetch failed");
    return handle(req);
  }) as typeof fetch;

  return {
    fetch: fetchImpl,
    stats,
    faults,
    /** Body of a successful sign-in without going through the network. */
    signInBody(email: string, extra: Record<string, unknown> = {}) {
      const created = createSession(`u-${email}`, extra);
      return { accessToken: created.accessToken, refreshToken: created.refreshToken, sid: created.sid };
    },
    /** The session's current `issued` refresh token (the only one the client should keep). */
    issuedFor(sid: string): string[] {
      return [...tokens].filter(([, row]) => row.sid === sid && row.state === "issued").map(([token]) => token);
    },
    isRevoked(sid: string): boolean {
      return sessions.get(sid)?.revoked === true;
    },
    revoke(sid: string) {
      revoke(sid);
    },
    /** `sid` of an access token. */
    sessionOf(accessToken: string): string {
      return (JSON.parse(atob(accessToken.split(".")[1].replace(/-/g, "+").replace(/_/g, "/"))) as { sid: string }).sid;
    },
    accountOf,
    /** The access token a step-up of that session would return, without going through the network. */
    stepUpToken(sid: string, amr: string): string {
      return access(sessions.get(sid)!.userId, sid, { amr: [amr], auth_time: Math.floor(o.now() / 1000) });
    },
    setOffline(value: boolean) {
      offline = value;
    },
    setInactive(value: boolean) {
      inactive = value;
    },
  };
}

export type FakeEngine = ReturnType<typeof fakeAuthEngine>;

// ── storage shared across "tabs" ───────────────────────────────────────────

/**
 * One localStorage for several tabs. `tab()` returns a `shared: true` view; its `subscribe`
 * reports (asynchronously, like the `storage` event) changes made by ANOTHER tab.
 */
export function storageHub() {
  const map = new Map<string, string>();
  const subs = new Set<{ tab: number; key: string; fn: () => void }>();
  let tabs = 0;
  const notify = (from: number, key: string) => {
    for (const sub of [...subs]) {
      if (sub.tab !== from && sub.key === key) setTimeout(sub.fn, 0);
    }
  };
  return {
    map,
    tab(o: { events?: boolean } = {}): TokenStorage {
      const id = ++tabs;
      const storage: TokenStorage = {
        shared: true,
        get: (key) => map.get(key) ?? null,
        set: (key, value) => {
          map.set(key, value);
          notify(id, key);
        },
        remove: (key) => {
          if (!map.has(key)) return;
          map.delete(key);
          notify(id, key);
        },
      };
      if (o.events !== false) {
        storage.subscribe = (key, fn) => {
          const sub = { tab: id, key, fn };
          subs.add(sub);
          return () => subs.delete(sub);
        };
      }
      return storage;
    },
    record(): Record<string, unknown> | null {
      const raw = map.get(NAMESPACE);
      return raw ? (JSON.parse(raw) as Record<string, unknown>) : null;
    },
  };
}

// ── fake BroadcastChannel ──────────────────────────────────────────────────

type Listener = (event: MessageEvent) => void;

/** Pass `hub.BC` to `broadcastSync(name, hub.BC)`: messages do not reach the same instance, only the others. */
export function channelHub() {
  const open = new Set<FakeChannel>();
  let posted = 0;
  class FakeChannel {
    readonly name: string;
    private readonly listeners = new Set<Listener>();
    private closed = false;
    constructor(name: string) {
      this.name = name;
      open.add(this);
    }
    postMessage(message: unknown): void {
      if (this.closed) throw new Error("channel closed");
      posted += 1;
      const data = JSON.parse(JSON.stringify(message));
      for (const other of open) {
        if (other === this || other.name !== this.name) continue;
        setTimeout(() => other.deliver(data), 0);
      }
    }
    deliver(data: unknown): void {
      if (this.closed) return;
      for (const l of [...this.listeners]) l(new MessageEvent("message", { data }));
    }
    addEventListener(_type: "message", l: Listener): void {
      this.listeners.add(l);
    }
    removeEventListener(_type: "message", l: Listener): void {
      this.listeners.delete(l);
    }
    close(): void {
      this.closed = true;
      open.delete(this);
    }
  }
  return {
    BC: FakeChannel,
    get posted() {
      return posted;
    },
    /** Everything sent over the channel (to check that it carries no tokens). */
    channel(name = NAMESPACE) {
      return broadcastSync(name, FakeChannel)!;
    },
  };
}

// ── fake Web Locks ─────────────────────────────────────────────────────────

/** Exclusive and first-come-first-served, per name. */
export function fakeLockManager(): LockManagerLike & { maxHeld: number; grants: number } {
  const tails = new Map<string, Promise<unknown>>();
  let held = 0;
  const manager = {
    maxHeld: 0,
    grants: 0,
    request<T>(name: string, _opts: { mode: "exclusive" }, callback: () => Promise<T>): Promise<T> {
      const tail = tails.get(name) ?? Promise.resolve();
      const run = tail.then(async () => {
        held += 1;
        manager.grants += 1;
        manager.maxHeld = Math.max(manager.maxHeld, held);
        try {
          return await callback();
        } finally {
          held -= 1;
        }
      });
      tails.set(
        name,
        run.then(
          () => undefined,
          () => undefined,
        ),
      );
      return run;
    },
  };
  return manager;
}

// ── multiple tabs ──────────────────────────────────────────────────────────

export interface TabsSetup {
  engine: FakeEngine;
  env: ReturnType<typeof manualEnv>;
  hub: ReturnType<typeof storageHub>;
  channels: ReturnType<typeof channelHub>;
  locks: ReturnType<typeof fakeLockManager>;
  tabs: VitralAuthClient[];
  add(extra?: Partial<VitralAuthOptions> & { events?: boolean }): VitralAuthClient;
  dispose(): void;
}

export function setupTabs(
  n: number,
  o: { engine?: Partial<FakeEngineOptions>; tab?: Partial<VitralAuthOptions> & { events?: boolean } } = {},
): TabsSetup {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, latencyMs: 10, ...o.engine });
  const hub = storageHub();
  const channels = channelHub();
  const locks = fakeLockManager();
  const tabs: VitralAuthClient[] = [];
  const add = (extra: Partial<VitralAuthOptions> & { events?: boolean } = {}) => {
    const merged = { ...o.tab, ...extra };
    const { events, ...opts } = merged;
    const auth = createVitralAuth({
      url: URL_BASE,
      storage: hub.tab({ events }),
      sync: channels.channel(),
      locks,
      fetch: engine.fetch,
      env,
      autoRefresh: false,
      ...opts,
    });
    tabs.push(auth);
    return auth;
  };
  for (let i = 0; i < n; i += 1) add();
  return {
    engine,
    env,
    hub,
    channels,
    locks,
    tabs,
    add,
    dispose() {
      for (const tab of tabs) tab.dispose();
    },
  };
}

export async function until(pred: () => boolean, ms = 3000, what = ""): Promise<void> {
  const start = Date.now();
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error(`timed out waiting${what ? `: ${what}` : ""}`);
    await Bun.sleep(5);
  }
}

/** Signs `tab` in with a new engine session and waits for the others to adopt it. */
export async function signInAll(setup: TabsSetup, email = "ana@x.test", into = setup.tabs[0]) {
  const body = setup.engine.signInBody(email);
  const result = await into.acceptSignInResponse({ accessToken: body.accessToken, refreshToken: body.refreshToken });
  await until(() => setup.tabs.every((t) => t.getState().status === "signedIn"), 3000, "all with session");
  return { ...body, result };
}

/** (a): three rounds in which five tabs force a refresh at once; one refresh per round. */
export async function rotationRounds(open: TabsSetup[], tab: Partial<VitralAuthOptions> & { events?: boolean } = {}) {
  const setup = setupTabs(5, { tab });
  open.push(setup);
  const { engine, env, tabs, hub } = setup;
  const signed = await signInAll(setup);
  for (let round = 1; round <= 3; round += 1) {
    // 35 s left: less than half the lifetime and less than the normal margin.
    env.advance(260_000);
    const results = await Promise.all(tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
    expect(engine.stats.refreshCalls).toBe(round);
    expect(engine.stats.revocations).toBe(0);
    expect(engine.stats.presentedSpent).toBe(0);
    expect(new Set(results).size).toBe(1);
    expect(results[0]).not.toBeNull();
    expect(hub.record()!.accessToken).toBe(results[0]!);
    expect(engine.issuedFor(signed.sid)).toEqual([hub.record()!.refreshToken as string]);
  }
  return setup;
}
