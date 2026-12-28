import type { TokenFetcher, VitralClient } from "@vitral-dev/client";
import {
  factorBody,
  readAccount,
  readBackupCodes,
  readCeremony,
  readEnrollment,
  readNamedPasskey,
  readPasskeys,
  type AccountInfo,
  type PasskeyActions,
  type TotpActions,
} from "./account";
import { defaultEnv, randomId, sleep, type AuthEnv } from "./env";
import {
  BAD_RESPONSE_MESSAGE,
  NETWORK_MESSAGE,
  VitralAuthError,
  errorFromResponse,
  isTerminalRefresh,
} from "./errors";
import { accessTtlMs, decodeAccessToken, localExpiresAt, looksLikeJwt } from "./jwt";
import { pickLock, type LockManagerLike, type RefreshLock } from "./lock";
import {
  localStorageStorage,
  memoryStorage,
  parseRecord,
  serializeRecord,
  storageKey,
  type StoredRecord,
  type TokenStorage,
} from "./storage";
import { broadcastSync, type SyncChannel, type SyncMessage } from "./sync";
import { deploymentOrigin, directTransport, type AuthPath, type AuthResponse, type AuthTransport } from "./transport";

/**
 * Session state in this tab. `userId` is `sub` and `sessionId` is `sid`, read from the
 * access token without verifying it: they are hints for the UI. The server does the authorizing.
 */
export type AuthState =
  | { status: "loading" }
  | { status: "signedOut" }
  | {
      status: "signedIn";
      userId: string;
      sessionId: string;
      issuer: string;
      /** Access token expiry in local clock time (ms). */
      expiresAt: number;
      amr?: string[];
      authTime?: number;
    };

export type SignedInState = Extract<AuthState, { status: "signedIn" }>;

/** What starting a sign-up or a recovery returns. Keep it in the app, never in a URL. */
export type EmailChallenge = { id: string; browserSecret: string };

/**
 * The bot challenge's token (Turnstile's `cf-turnstile-response`, or your verifier's). Only needed when
 * the engine has `native.botProtection`. It works once: get a new one for every call, also after an error.
 */
export type BotTokenInput = { botToken?: string };

export type SignInResult =
  | { status: "signedIn"; state: SignedInState }
  | { status: "mfaRequired"; challenge: { id: string; mfaToken: string } };

export type SessionInfo = {
  id: string;
  createdAt: string;
  expiresAt: string;
  /** Up to 5 minutes behind. */
  lastSeenAt: string;
  /** Browser and OS family (`Chrome on macOS`), or `Unknown`. */
  device: string;
  /** The session that asks. */
  current: boolean;
};

export type MfaVerifyInput = { id: string; mfaToken: string } & ({ code: string } | { backupCode: string });

/** `magic`: link by email. `otp`: code by email. Both routes return the same thing. */
export type EmailSignInKind = "magic" | "otp";

export type OAuthProvider = "google" | "github" | "claude";

/**
 * What `/auth/oauth/{p}/start` returns. `state`, `nonce`, and `codeVerifier` are kept in the
 * browser until the callback; never in a URL.
 */
export type OAuthStart = { authorizationUrl: string; state: string; nonce: string; codeVerifier: string };

export type OAuthCallbackInput = {
  provider: OAuthProvider;
  code: string;
  state: string;
  codeVerifier: string;
  nonce: string;
  /** The `iss` parameter of the redirect. Required for `claude` (`invalid issuer` without it), ignored for the others. */
  iss?: string;
};

/** What an adapter consumes (C3). */
export interface AuthClient {
  getState(): AuthState;
  /** Calls `l` immediately with the current state, like `onAuthChange`. */
  subscribe(l: (s: AuthState) => void): () => void;
  /** Resolves once the state is no longer `loading`. */
  ready(): Promise<AuthState>;
  fetchAccessToken(o?: { forceRefreshToken?: boolean }): Promise<string | null>;
  signIn: { password(i: { email: string; password: string }): Promise<SignInResult> };
  signUp: {
    password(i: { email: string; password: string } & BotTokenInput): Promise<EmailChallenge>;
    verify(i: EmailChallenge & { code: string }): Promise<SignInResult>;
  };
  recovery: {
    start(i: { email: string } & BotTokenInput): Promise<EmailChallenge>;
    complete(i: EmailChallenge & { code: string; newPassword: string }): Promise<void>;
  };
  mfa: { verify(i: MfaVerifyInput): Promise<SignInResult> };
  /** Magic link and email code (`magic` / `otp` in `native.methods`). */
  email: {
    start(i: { email: string; kind: EmailSignInKind }): Promise<EmailChallenge>;
    complete(i: EmailChallenge & { kind: EmailSignInKind; code: string }): Promise<SignInResult>;
  };
  /** Google, GitHub and Claude (`google` / `github` / `claude` in `native.methods`). */
  oauth: {
    start(i: { provider: OAuthProvider }): Promise<OAuthStart>;
    callback(i: OAuthCallbackInput): Promise<SignInResult>;
  };
  /** What the account has: verified email, password, second factor, passkeys, linked providers. */
  getAccount(): Promise<AccountInfo>;
  /** The authenticator app of the signed-in user (`totp` in `native.methods`). */
  totp: TotpActions;
  /**
   * The passkeys of the signed-in user (`passkey` in `native.methods`). The requests only: calling
   * `navigator.credentials` and converting its buffers is up to the caller.
   */
  passkeys: PasskeyActions;
  /** Closes the user's other sessions. The current one stays signed in. */
  changePassword(i: { currentPassword: string; newPassword: string }): Promise<void>;
  listSessions(): Promise<SessionInfo[]>;
  /** Revoking the current session is the same as `signOut()`. */
  revokeSession(sessionId: string): Promise<void>;
  /** Closes the user's other sessions and keeps this one. `revoked` is how many it closed. */
  revokeOtherSessions(): Promise<{ revoked: number }>;
  signOut(): Promise<{ serverRevoked: boolean }>;
}

export interface VitralAuthOptions {
  /** The deployment's `http(s)://` or `ws(s)://` URL; only the origin is kept. */
  url: string;
  /** Defaults to localStorage if it is writable; otherwise memory. */
  storage?: TokenStorage | "localStorage" | "memory";
  /** Defaults to `directTransport({ url, fetch })`. */
  transport?: AuthTransport;
  /** Defaults to `pickLock({ locks, storage })`. */
  lock?: RefreshLock;
  /**
   * Web Locks for `pickLock`. Without the key, `globalThis.navigator?.locks`. With the key set to
   * `undefined` or `null`, there are no Web Locks (storage lease or in-process lock).
   */
  locks?: LockManagerLike | null;
  /** Defaults to `broadcastSync(namespace)`. `false`: only the `storage` event. */
  sync?: SyncChannel | false;
  fetch?: typeof fetch;
  /** Defaults to `vitral-auth:v1:<origin>`. */
  namespace?: string;
  env?: Partial<AuthEnv>;
  /** Refresh before expiry while this tab has a session. Defaults to true. */
  autoRefresh?: boolean;
  /**
   * Defaults to true. false: on creation it neither reads storage nor makes requests; it stays
   * `loading` and `ready()` does not resolve (used by proxy mode on the server, during SSR).
   */
  restore?: boolean;
}

type Mode = "initial" | "normal" | "forced" | "proactive" | "check" | "signout" | "adopt";

/** Margin for a normal call: with less than this left, the token is refreshed. */
const NORMAL_MARGIN_MS = 60_000;
/** Sign-out needs a bearer token that will not expire in transit. */
const SIGNOUT_MARGIN_MS = 10_000;
const PROACTIVE_LEAD_MS = 60_000;
const PROACTIVE_JITTER_MS = 20_000;
/**
 * Retries inside the lock. A retry only happens if it goes out at most `RETRY_BUDGET_MS`
 * after the first attempt, so it lands within the engine's 5 s grace period (with 1 s of slack
 * for latency). With `directTransport`'s 3 s refresh timeout: fast failures → +300 ms and
 * +1.3 s; a timeout → one retry at 3.3 s and nothing more.
 */
const RETRY_DELAYS_MS = [300, 1000];
const RETRY_BUDGET_MS = 4000;
const BACKOFF_START_MS = 2000;
const BACKOFF_CAP_MS = 60_000;
const MAX_TIMER_MS = 2_147_483_647;

/** Request fields that must never appear in an error message. */
const SECRET_FIELDS = [
  "password",
  "newPassword",
  "currentPassword",
  "code",
  "backupCode",
  "browserSecret",
  "mfaToken",
  "refreshToken",
  "codeVerifier",
  "nonce",
  "state",
  "botToken",
];

const EMAIL_KINDS: readonly EmailSignInKind[] = ["magic", "otp"];
const OAUTH_PROVIDERS: readonly OAuthProvider[] = ["google", "github", "claude"];

/** The kind and the provider go into the path: a value outside the list never builds a URL. */
function checkKind(kind: unknown): EmailSignInKind {
  if (!EMAIL_KINDS.includes(kind as EmailSignInKind)) throw new VitralAuthError("bad_request", "invalid email sign-in kind");
  return kind as EmailSignInKind;
}

function checkProvider(provider: unknown): OAuthProvider {
  if (!OAUTH_PROVIDERS.includes(provider as OAuthProvider)) throw new VitralAuthError("bad_request", "invalid provider");
  return provider as OAuthProvider;
}

function secretsOf(body: unknown, accessToken?: string): string[] {
  const out: string[] = [];
  if (accessToken) out.push(accessToken);
  if (body && typeof body === "object" && !Array.isArray(body)) {
    for (const field of SECRET_FIELDS) {
      const value = (body as Record<string, unknown>)[field];
      if (typeof value === "string" && value !== "") out.push(value);
    }
  }
  return out;
}

/** The field is only sent when there is a token: without one the body is the same as always. */
function withBotToken(body: Record<string, string>, i: BotTokenInput): Record<string, string> {
  return i.botToken === undefined ? body : { ...body, botToken: i.botToken };
}

function toAuthError(error: unknown): VitralAuthError {
  return error instanceof VitralAuthError ? error : new VitralAuthError("network", NETWORK_MESSAGE);
}

function badResponse(status: number): VitralAuthError {
  return new VitralAuthError("internal", BAD_RESPONSE_MESSAGE, { status });
}

/** The checked answer, or `internal` when the server sent something else. */
function checked<T>(value: T | null): T {
  if (value === null) throw badResponse(200);
  return value;
}

function sameState(a: AuthState, b: AuthState): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

function identityKey(state: AuthState): string | null {
  if (state.status === "loading") return null;
  return state.status === "signedIn" ? `in:${state.sessionId}` : "out";
}

function resolveStorage(option: VitralAuthOptions["storage"]): TokenStorage {
  if (option === "memory") return memoryStorage();
  if (option === undefined || option === "localStorage") return localStorageStorage() ?? memoryStorage();
  return option;
}

/**
 * Native auth client for a deployment. One instance per tab and deployment.
 * At most one refresh in flight per deployment across tabs: take the lock, re-read storage
 * inside the lock, and write before releasing it.
 */
export class VitralAuthClient implements AuthClient {
  readonly origin: string;
  readonly namespace: string;
  private readonly storage: TokenStorage;
  private readonly transport: AuthTransport;
  private readonly lock: RefreshLock;
  private readonly channel: SyncChannel | null;
  private readonly env: AuthEnv;
  private readonly autoRefresh: boolean;
  private readonly tabId: string;

  private state: AuthState = { status: "loading" };
  private readonly listeners = new Set<(s: AuthState) => void>();
  private readyWaiters: ((s: AuthState) => void)[] = [];
  private inflight: Promise<string | null> | null = null;
  private checking: Promise<void> | null = null;
  /** Last token handed to a forced call: another forced call will not receive it again. */
  private lastForced: string | null = null;
  private refreshTimer: ReturnType<typeof setTimeout> | null = null;
  private scheduledFor: string | null = null;
  private backoffTimer: ReturnType<typeof setTimeout> | null = null;
  private backoffMs = 0;
  private disposed = false;
  /** `refreshLocked` calls in progress: the channel closes when this reaches 0 after `dispose()`. */
  private busy = 0;
  private channelClosed = false;
  /**
   * The record that could not be written (`storage.set` threw) and `base`, what storage held at
   * that moment. While storage still holds `base`, this tab uses `record`: it never presents an
   * already-redeemed refresh token again. If storage changes (another tab wrote or removed it),
   * storage wins.
   */
  private unsaved: { record: StoredRecord; base: string | null } | null = null;
  private readonly cleanups: (() => void)[] = [];

  readonly signIn: AuthClient["signIn"];
  readonly signUp: AuthClient["signUp"];
  readonly recovery: AuthClient["recovery"];
  readonly mfa: AuthClient["mfa"];
  readonly email: AuthClient["email"];
  readonly oauth: AuthClient["oauth"];
  readonly totp: AuthClient["totp"];
  readonly passkeys: AuthClient["passkeys"];

  constructor(opts: VitralAuthOptions) {
    this.env = { ...defaultEnv(), ...(opts.env ?? {}) } as AuthEnv;
    this.origin = deploymentOrigin(opts.url);
    this.namespace = opts.namespace ?? storageKey(this.origin);
    this.storage = resolveStorage(opts.storage);
    this.transport =
      opts.transport ??
      directTransport({ url: this.origin, fetch: opts.fetch, setTimeout: this.env.setTimeout, clearTimeout: this.env.clearTimeout });
    const locks =
      "locks" in opts ? opts.locks : (globalThis as { navigator?: { locks?: LockManagerLike } }).navigator?.locks;
    this.lock = opts.lock ?? pickLock({ locks, storage: this.storage, name: this.namespace, env: this.env });
    this.channel = opts.sync === false ? null : (opts.sync ?? broadcastSync(this.namespace));
    this.autoRefresh = opts.autoRefresh !== false;
    this.tabId = randomId(this.env);

    this.signIn = {
      password: async (i) => this.acceptSignInResponse(await this.request("POST", "/auth/password/sign-in", { email: i.email, password: i.password })),
    };
    this.signUp = {
      password: async (i) =>
        this.challengeFrom(
          await this.request("POST", "/auth/password/sign-up", withBotToken({ email: i.email, password: i.password }, i)),
        ),
      verify: async (i) =>
        this.acceptSignInResponse(
          await this.request("POST", "/auth/password/verify", { id: i.id, browserSecret: i.browserSecret, code: i.code }),
        ),
    };
    this.recovery = {
      start: async (i) =>
        this.challengeFrom(await this.request("POST", "/auth/password/recovery", withBotToken({ email: i.email }, i))),
      complete: async (i) => {
        await this.request("POST", "/auth/password/recovery/complete", {
          id: i.id,
          browserSecret: i.browserSecret,
          code: i.code,
          newPassword: i.newPassword,
        });
        // Recovery revokes all of that user's sessions: if this tab's session was one of them, notice it now.
        if (this.state.status === "signedIn") await this.checkSession();
      },
    };
    this.mfa = {
      verify: async (i) => {
        const body: Record<string, string> = { id: i.id, mfaToken: i.mfaToken };
        if ("code" in i) body.code = i.code;
        else body.backupCode = i.backupCode;
        return this.acceptSignInResponse(await this.request("POST", "/auth/totp/verify", body));
      },
    };
    this.email = {
      start: async (i) => {
        const kind = checkKind(i.kind);
        return this.challengeFrom(await this.request("POST", `/auth/email/${kind}`, { email: i.email }));
      },
      complete: async (i) => {
        const kind = checkKind(i.kind);
        return this.acceptSignInResponse(
          await this.request("POST", `/auth/email/${kind}/complete`, { id: i.id, browserSecret: i.browserSecret, code: i.code }),
        );
      },
    };
    this.oauth = {
      start: async (i) => {
        const provider = checkProvider(i.provider);
        const body = await this.request<Record<string, unknown> | null>("POST", `/auth/oauth/${provider}/start`, {});
        if (
          !body ||
          typeof body.authorizationUrl !== "string" ||
          typeof body.state !== "string" ||
          typeof body.nonce !== "string" ||
          typeof body.codeVerifier !== "string"
        ) {
          throw badResponse(200);
        }
        return { authorizationUrl: body.authorizationUrl, state: body.state, nonce: body.nonce, codeVerifier: body.codeVerifier };
      },
      callback: async (i) => {
        const provider = checkProvider(i.provider);
        return this.acceptSignInResponse(
          await this.request("POST", `/auth/oauth/${provider}/callback`, {
            code: i.code,
            state: i.state,
            codeVerifier: i.codeVerifier,
            nonce: i.nonce,
            ...(i.iss === undefined ? {} : { iss: i.iss }),
          }),
        );
      },
    };

    const send = (path: AuthPath, body: unknown) => this.request("POST", path, body, { bearer: true });
    this.totp = {
      enroll: async () => checked(readEnrollment(await send("/auth/totp/enroll", {}))),
      completeEnrollment: async (i) => checked(readBackupCodes(await send("/auth/totp/enroll/complete", { code: i.code }))),
      stepUp: async (i) => {
        await this.acceptStepUpResponse(await send("/auth/totp/verify", factorBody(i)));
      },
      regenerateBackupCodes: async (i) => checked(readBackupCodes(await send("/auth/totp/backup/regenerate", { code: i.code }))),
      remove: async (i) => {
        await send("/auth/totp/remove", factorBody(i));
      },
    };
    this.passkeys = {
      registerStart: async () => checked(readCeremony(await send("/auth/passkey/register/start", {}))),
      registerComplete: async (i) => {
        const body: Record<string, unknown> = { id: i.id, credential: i.credential };
        if (i.name !== undefined) body.name = i.name;
        return checked(readNamedPasskey(await send("/auth/passkey/register/complete", body)));
      },
      stepUpStart: async () => checked(readCeremony(await send("/auth/passkey/authenticate/start", { stepUp: true }))),
      stepUpComplete: async (i) => {
        await this.acceptStepUpResponse(
          await send("/auth/passkey/authenticate/complete", { id: i.id, credential: i.credential }),
        );
      },
      list: async () => checked(readPasskeys(await send("/auth/passkey/list", {}))),
      rename: async (i) => checked(readNamedPasskey(await send("/auth/passkey/rename", { id: i.id, name: i.name }))),
      remove: async (i) => {
        await send("/auth/passkey/remove", { id: i.id });
      },
    };

    if (this.storage.subscribe) this.cleanups.push(this.storage.subscribe(this.namespace, () => this.onExternal(null)));
    if (this.channel) {
      this.cleanups.push(
        this.channel.subscribe((m) => {
          if (m.from !== this.tabId) this.onExternal(m);
        }),
      );
    }
    if (this.env.onOnline) {
      this.cleanups.push(
        this.env.onOnline(() => {
          if (!this.backoffTimer) return;
          this.env.clearTimeout(this.backoffTimer);
          this.backoffTimer = null;
          void this.runRefresh(this.retryMode()).catch(() => undefined);
        }),
      );
    }
    if (opts.restore !== false) this.init();
  }

  // ── state ─────────────────────────────────────────────────────────────────

  getState(): AuthState {
    return this.state;
  }

  subscribe(l: (s: AuthState) => void): () => void {
    this.listeners.add(l);
    l(this.state);
    return () => {
      this.listeners.delete(l);
    };
  }

  ready(): Promise<AuthState> {
    if (this.state.status !== "loading" || this.disposed) return Promise.resolve(this.state);
    return new Promise((resolve) => this.readyWaiters.push(resolve));
  }

  private setState(next: AuthState): void {
    if (sameState(this.state, next)) return;
    this.state = next;
    if (next.status !== "loading") {
      const waiters = this.readyWaiters.splice(0);
      for (const resolve of waiters) resolve(next);
    }
    for (const l of [...this.listeners]) {
      try {
        l(next);
      } catch {
        // A listener that throws does not stop the others.
      }
    }
  }

  private init(): void {
    let raw: string | null;
    try {
      raw = this.storage.get(this.namespace);
    } catch {
      this.setState({ status: "signedOut" });
      return;
    }
    const parsed = parseRecord(raw);
    if (parsed.kind === "corrupt") this.safeRemove();
    if (parsed.kind === "future") {
      this.setState({ status: "signedOut" });
      return;
    }
    if (parsed.kind !== "ok") {
      // In proxy mode the cookie may exist: a refresh will tell.
      if (!this.transport.refreshTokenInJs) this.initialRefresh();
      else this.setState({ status: "signedOut" });
      return;
    }
    if (this.pick(parsed.record, "normal")) {
      this.applyRecord(parsed.record);
      return;
    }
    this.initialRefresh();
  }

  private initialRefresh(): void {
    const settle = () => {
      if (this.state.status !== "loading") return;
      const rec = this.readRecord();
      if (!rec && !this.transport.refreshTokenInJs && this.backoffTimer) {
        // Proxy mode with a transient failure: the cookie may still be there. No session for
        // now, but the backoff retries `initial`.
        this.setState({ status: "signedOut" });
        return;
      }
      this.applyRecord(rec);
    };
    void this.runRefresh("initial").then(settle, settle);
  }

  /** Record → state. Schedules the proactive refresh if the token changed. */
  private applyRecord(rec: StoredRecord | null): void {
    if (!rec) {
      this.clearRefreshTimer();
      this.clearBackoff();
      this.lastForced = null;
      this.setState({ status: "signedOut" });
      return;
    }
    if (this.state.status === "signedIn" && this.state.sessionId !== rec.sessionId) this.lastForced = null;
    const claims = rec.accessToken ? decodeAccessToken(rec.accessToken) : null;
    const next: SignedInState = {
      status: "signedIn",
      userId: rec.userId,
      sessionId: rec.sessionId,
      issuer: rec.issuer,
      expiresAt: rec.expiresAt ?? 0,
    };
    if (claims?.amr) next.amr = claims.amr;
    if (claims?.auth_time !== undefined) next.authTime = claims.auth_time;
    this.setState(next);
    this.scheduleProactive(rec);
  }

  // ── storage ───────────────────────────────────────────────────────────────

  private readRecord(): StoredRecord | null {
    let raw: string | null;
    try {
      raw = this.storage.get(this.namespace);
    } catch {
      return this.unsaved?.record ?? null;
    }
    if (this.unsaved) {
      if (raw === this.unsaved.base) return this.unsaved.record;
      this.unsaved = null;
    }
    const parsed = parseRecord(raw);
    if (parsed.kind === "corrupt") this.safeRemove();
    return parsed.kind === "ok" ? parsed.record : null;
  }

  /**
   * If `storage.set` throws (out of quota), the record stays in memory and this tab keeps
   * using it. Other tabs still see the previous record: if they refresh with it after the
   * 5 s grace period, the engine treats it as reuse and revokes the session.
   */
  private writeRecord(rec: StoredRecord): void {
    let base: string | null = null;
    try {
      base = this.storage.get(this.namespace);
    } catch {
      base = null;
    }
    try {
      this.storage.set(this.namespace, serializeRecord(rec));
      this.unsaved = null;
    } catch {
      this.unsaved = { record: rec, base };
    }
  }

  private safeRemove(): void {
    this.unsaved = null;
    try {
      this.storage.remove(this.namespace);
    } catch {
      // Nothing else to do.
    }
  }

  private post(kind: SyncMessage["kind"], sessionId?: string): void {
    if (!this.channel) return;
    const m: SyncMessage = { v: 1, kind, from: this.tabId };
    if (sessionId) m.sessionId = sessionId;
    this.channel.post(m);
  }

  /** Another tab changed something (`storage` event or channel). Re-reading is idempotent. */
  private onExternal(m: SyncMessage | null): void {
    if (this.disposed) return;
    if (this.storage.shared) {
      const rec = this.readRecord();
      // While loading with an old token, the initial refresh decides.
      if (this.state.status === "loading" && rec && !this.pick(rec, "normal")) return;
      this.applyRecord(rec);
      return;
    }
    if (!m) return;
    if (m.kind === "signedOut" && m.sessionId && this.state.status === "signedIn" && this.state.sessionId === m.sessionId) {
      this.safeRemove();
      this.applyRecord(null);
      return;
    }
    if (m.kind === "signedIn" && !this.transport.refreshTokenInJs) {
      void this.lock.run(() => this.refreshLocked("adopt")).catch(() => undefined);
    }
  }

  private recordFromTokens(body: unknown, receivedAt: number): StoredRecord | null {
    if (!body || typeof body !== "object" || Array.isArray(body)) return null;
    const value = body as Record<string, unknown>;
    let refresh: string | null = null;
    if (this.transport.refreshTokenInJs) {
      if (typeof value.refreshToken !== "string" || !/^\S{1,512}$/.test(value.refreshToken)) return null;
      refresh = value.refreshToken;
    }
    const access = this.accessFrom(value, receivedAt);
    return access && { v: 1, refreshToken: refresh, ...access };
  }

  /** The part of a record that comes from `accessToken`. Any other token in the body is ignored. */
  private accessFrom(value: Record<string, unknown>, receivedAt: number): Omit<StoredRecord, "v" | "refreshToken"> | null {
    if (!looksLikeJwt(value.accessToken)) return null;
    const claims = decodeAccessToken(value.accessToken);
    if (!claims?.sub || !claims.sid || claims.sub.length > 256 || claims.sid.length > 128) return null;
    let expiresAt = localExpiresAt(claims, receivedAt);
    if (expiresAt === null) return null;
    // The proxy may return a reused access token: `expiresIn` (seconds left according to the
    // server) takes precedence over `exp − iat`, but never exceeds the token's lifetime.
    const expiresIn = value.expiresIn;
    if (
      !this.transport.refreshTokenInJs &&
      typeof expiresIn === "number" &&
      Number.isFinite(expiresIn) &&
      expiresIn > 0 &&
      expiresIn <= accessTtlMs(claims) / 1000
    ) {
      expiresAt = receivedAt + expiresIn * 1000 - 5000;
    }
    return {
      accessToken: value.accessToken,
      expiresAt,
      userId: claims.sub,
      sessionId: claims.sid,
      issuer: claims.iss ?? "",
      updatedAt: receivedAt,
    };
  }

  // ── refresh ───────────────────────────────────────────────────────────────

  /** The stored token if it is good enough for this mode, or null if we must go to the network. */
  private pick(rec: StoredRecord, mode: Mode, snapshot?: { accessToken: string | null }): string | null {
    const token = rec.accessToken;
    if (!token || rec.expiresAt === null) return null;
    const left = rec.expiresAt - this.env.now();
    const ttl = accessTtlMs(decodeAccessToken(token));
    switch (mode) {
      case "initial":
      case "normal":
        return left > Math.min(NORMAL_MARGIN_MS, ttl / 2) ? token : null;
      case "forced":
        return left > ttl / 2 && token !== this.lastForced ? token : null;
      case "proactive":
        return left > ttl / 2 ? token : null;
      case "signout":
        return left > SIGNOUT_MARGIN_MS ? token : null;
      case "check":
        // Another tab already refreshed (or another session signed in) after the notice: that is the answer.
        return snapshot !== undefined && token !== snapshot.accessToken && left > 0 ? token : null;
      case "adopt":
        return null;
    }
  }

  async fetchAccessToken(o?: { forceRefreshToken?: boolean }): Promise<string | null> {
    if (this.disposed) return null;
    await this.ready();
    const forced = o?.forceRefreshToken === true;
    const rec = this.readRecord();
    if (!rec) {
      if (this.state.status === "signedIn") this.applyRecord(null);
      return null;
    }
    if (this.state.status !== "signedIn" || this.state.sessionId !== rec.sessionId || this.scheduledFor !== rec.accessToken) {
      this.applyRecord(rec);
    }
    const token = this.pick(rec, forced ? "forced" : "normal");
    if (token) {
      if (forced) this.lastForced = token;
      return token;
    }
    return this.runRefresh(forced ? "forced" : "normal");
  }

  /** One promise per tab. A forced call that joins it does not settle for the token it already received. */
  private runRefresh(mode: "initial" | "normal" | "forced" | "proactive"): Promise<string | null> {
    const joined = this.inflight;
    if (!joined) return this.startRefresh(mode);
    if (mode !== "forced") return joined;
    const before = this.lastForced;
    return joined.then((token) => {
      if (token !== null && token === before) return this.startRefresh("forced");
      if (token !== null) this.lastForced = token;
      return token;
    });
  }

  private startRefresh(mode: "initial" | "normal" | "forced" | "proactive"): Promise<string | null> {
    const p = this.lock.run(() => this.refreshLocked(mode)).then((token) => {
      if (mode === "forced" && token !== null) this.lastForced = token;
      return token;
    });
    this.inflight = p;
    const clear = () => {
      if (this.inflight === p) this.inflight = null;
    };
    p.then(clear, clear);
    return p;
  }

  /**
   * Runs with the lock held. Calls nothing that takes the lock again. Re-reads storage: if another
   * tab already refreshed, it adopts that token without a network call. Writes the result before
   * releasing the lock.
   */
  private async refreshLocked(mode: Mode, snapshot?: { accessToken: string | null }): Promise<string | null> {
    this.busy += 1;
    try {
      return await this.refreshLockedBody(mode, snapshot);
    } finally {
      this.busy -= 1;
      if (this.disposed && this.busy === 0) this.closeChannel();
    }
  }

  private async refreshLockedBody(mode: Mode, snapshot?: { accessToken: string | null }): Promise<string | null> {
    if (this.disposed) return null;
    const proxy = !this.transport.refreshTokenInJs;
    const rec = this.readRecord();
    if (!rec && !(proxy && (mode === "initial" || mode === "adopt"))) {
      this.applyRecord(null);
      return null;
    }
    if (rec) {
      const token = this.pick(rec, mode, snapshot);
      if (token) {
        this.applyRecord(rec);
        return token;
      }
      if (!proxy && rec.refreshToken === null) {
        // Left by an instance in proxy mode: without a refresh token in JS there is no way to refresh.
        this.signOutLocally(rec);
        return null;
      }
    }
    const presented = rec?.refreshToken ?? null;
    // In proxy mode, `reuse` lets the proxy return the cookie's access token if more than half
    // its lifetime remains: a page load, a new tab, or an adoption does not rotate. `forced`,
    // `check`, and `signout` always go to the engine.
    const reuse = mode === "initial" || mode === "adopt" || mode === "normal" || mode === "proactive";
    const body = proxy ? (reuse ? { reuse: true } : {}) : { refreshToken: presented };
    let lastError: VitralAuthError | null = null;
    const firstSent = this.env.now();
    for (let attempt = 0; ; attempt += 1) {
      let res: AuthResponse | null = null;
      try {
        res = await this.transport.send({ method: "POST", path: "/auth/token/refresh", body });
      } catch (error) {
        lastError = toAuthError(error);
      }
      if (res && res.status >= 200 && res.status < 300) {
        const next = this.recordFromTokens(res.body, this.env.now());
        if (next) {
          // The engine already redeemed `presented`: save and broadcast even if this instance was
          // disposed, or the next tab would present a redeemed refresh token (reuse).
          this.writeRecord(next);
          this.post(rec && rec.sessionId === next.sessionId ? "changed" : "signedIn", next.sessionId);
          if (this.disposed) return null;
          this.clearBackoff();
          this.applyRecord(next);
          return next.accessToken;
        }
        if (this.disposed) return null;
        lastError = badResponse(res.status);
        break;
      }
      if (this.disposed) return null;
      if (res) {
        const err = errorFromResponse(res.status, res.body, res.retryAfter, presented ? [presented] : []);
        if (isTerminalRefresh(err.code)) {
          this.signOutLocally(rec);
          return null;
        }
        if (err.code === "invalid_refresh") {
          // Grace period expired: another tab may have saved the successor. If not, the session is over.
          const again = this.readRecord();
          if (again && rec && again.refreshToken !== null && again.refreshToken !== rec.refreshToken) {
            this.applyRecord(again);
            return again.accessToken !== null && again.expiresAt !== null && again.expiresAt > this.env.now()
              ? again.accessToken
              : null;
          }
          this.signOutLocally(again ?? rec);
          return null;
        }
        lastError = err;
        // 409 (`too many outstanding refresh tokens`), 429, and other 4xx: back off, no retry here.
        if (res.status < 500) break;
      }
      if (attempt >= RETRY_DELAYS_MS.length) break;
      // A retry outside the grace period would count as reuse if the engine already processed a lost attempt.
      if (this.env.now() - firstSent + RETRY_DELAYS_MS[attempt] > RETRY_BUDGET_MS) break;
      await sleep(this.env, RETRY_DELAYS_MS[attempt]);
      if (this.disposed) return null;
    }
    // Transient: keep the tokens, stay `signedIn`, and retry with backoff.
    this.scheduleBackoff();
    const current = rec?.accessToken ?? null;
    if (
      rec &&
      current !== null &&
      rec.expiresAt !== null &&
      rec.expiresAt > this.env.now() &&
      !(mode === "forced" && current === this.lastForced)
    ) {
      return current;
    }
    throw lastError ?? new VitralAuthError("network", NETWORK_MESSAGE);
  }

  /** Removes the record, notifies the other tabs, and ends up `signedOut`. */
  private signOutLocally(rec: StoredRecord | null): void {
    const stored = this.readRecord();
    if (!stored || !rec || stored.sessionId === rec.sessionId) this.safeRemove();
    const sid = rec?.sessionId ?? (this.state.status === "signedIn" ? this.state.sessionId : undefined);
    if (sid) this.post("signedOut", sid);
    this.applyRecord(null);
  }

  private scheduleProactive(rec: StoredRecord): void {
    if (this.scheduledFor === rec.accessToken && this.refreshTimer) return;
    this.clearRefreshTimer();
    if (!this.autoRefresh || this.disposed || !rec.accessToken || rec.expiresAt === null) return;
    this.scheduledFor = rec.accessToken;
    const want = rec.expiresAt - this.env.now() - PROACTIVE_LEAD_MS - this.env.random() * PROACTIVE_JITTER_MS;
    const delay = Math.min(MAX_TIMER_MS, Math.max(1000, want));
    this.refreshTimer = this.env.setTimeout(() => {
      this.refreshTimer = null;
      this.scheduledFor = null;
      void this.runRefresh("proactive").catch(() => undefined);
    }, delay);
  }

  private clearRefreshTimer(): void {
    if (this.refreshTimer) this.env.clearTimeout(this.refreshTimer);
    this.refreshTimer = null;
    this.scheduledFor = null;
  }

  private scheduleBackoff(): void {
    if (this.disposed) return;
    if (this.backoffTimer) this.env.clearTimeout(this.backoffTimer);
    this.backoffMs = this.backoffMs === 0 ? BACKOFF_START_MS : Math.min(this.backoffMs * 2, BACKOFF_CAP_MS);
    this.backoffTimer = this.env.setTimeout(() => {
      this.backoffTimer = null;
      void this.runRefresh(this.retryMode()).catch(() => undefined);
    }, this.backoffMs);
  }

  /** Proxy mode without a record: the cookie may exist, so the retry is another initial load. */
  private retryMode(): "initial" | "proactive" {
    return !this.transport.refreshTokenInJs && !this.readRecord() ? "initial" : "proactive";
  }

  private clearBackoff(): void {
    if (this.backoffTimer) this.env.clearTimeout(this.backoffTimer);
    this.backoffTimer = null;
    this.backoffMs = 0;
  }

  /**
   * Is the session still alive? One check at a time: N subscriptions with `NOT_LOGGED_IN` produce
   * a single one. Goes to the network unless another tab already refreshed after the notice.
   */
  checkSession(): Promise<void> {
    if (this.checking) return this.checking;
    const rec = this.readRecord();
    if (!rec) {
      if (this.state.status === "signedIn") this.applyRecord(null);
      return Promise.resolve();
    }
    const snapshot = { accessToken: rec.accessToken };
    const p = this.lock.run(() => this.refreshLocked("check", snapshot)).then(
      () => undefined,
      () => undefined,
    );
    this.checking = p;
    void p.then(() => {
      if (this.checking === p) this.checking = null;
    });
    return p;
  }

  // ── sign-in and sign-out ──────────────────────────────────────────────────

  private challengeFrom(body: unknown): EmailChallenge {
    const value = body as { id?: unknown; browserSecret?: unknown } | null;
    if (!value || typeof value.id !== "string" || typeof value.browserSecret !== "string") throw badResponse(200);
    return { id: value.id, browserSecret: value.browserSecret };
  }

  /**
   * Any first-factor route that returns tokens or an MFA challenge. With tokens, under the
   * lock: signs out any other stored session (best-effort), writes the record, and broadcasts.
   */
  async acceptSignInResponse(body: unknown): Promise<SignInResult> {
    const value = body as { mfaRequired?: unknown; id?: unknown; mfaToken?: unknown } | null;
    if (value && typeof value === "object" && value.mfaRequired === true) {
      if (typeof value.id !== "string" || typeof value.mfaToken !== "string") throw badResponse(200);
      return { status: "mfaRequired", challenge: { id: value.id, mfaToken: value.mfaToken } };
    }
    const next = this.recordFromTokens(body, this.env.now());
    if (!next) throw badResponse(200);
    await this.lock.run(async () => {
      const prev = this.readRecord();
      if (prev && prev.sessionId !== next.sessionId && prev.accessToken) {
        // An orphaned session counts toward the 100-per-user cap for 30 days.
        try {
          await this.transport.send({ method: "POST", path: "/auth/sign-out", accessToken: prev.accessToken });
        } catch {
          // Best-effort.
        }
      }
      this.writeRecord(next);
      this.lastForced = null;
      this.clearBackoff();
      this.post("signedIn", next.sessionId);
      this.applyRecord(next);
    });
    return { status: "signedIn", state: { ...(this.state as SignedInState) } };
  }

  /**
   * The answer of a step-up (`{ accessToken }`): a token for the session that is already open, with a
   * fresh `auth_time`. Under the lock, it replaces the stored access token and nothing else. A token of
   * another user or session is rejected (`session_inactive`) and the stored record stays as it was, so
   * a step-up never signs anyone in: that is `acceptSignInResponse`.
   */
  async acceptStepUpResponse(body: unknown): Promise<void> {
    const receivedAt = this.env.now();
    const access = body && typeof body === "object" ? this.accessFrom(body as Record<string, unknown>, receivedAt) : null;
    if (!access) throw badResponse(200);
    await this.lock.run(async () => {
      // Another tab may have signed out, or in as someone else, while the request was in flight.
      const rec = this.readRecord();
      if (!rec) throw new VitralAuthError("not_logged_in", "NOT_LOGGED_IN");
      if (rec.sessionId !== access.sessionId || rec.userId !== access.userId || rec.issuer !== access.issuer) {
        throw new VitralAuthError("session_inactive", "the step-up belongs to another session");
      }
      const next: StoredRecord = { ...rec, accessToken: access.accessToken, expiresAt: access.expiresAt, updatedAt: receivedAt };
      this.writeRecord(next);
      this.post("changed", next.sessionId);
      if (!this.disposed) this.applyRecord(next);
    });
  }

  /**
   * Always clears the local session and broadcasts. Under the lock: if another tab is
   * refreshing, that finishes first and the sign-out uses the new tokens.
   */
  async signOut(): Promise<{ serverRevoked: boolean }> {
    let token: string | null = null;
    let alreadyGone = false;
    const proxy = !this.transport.refreshTokenInJs;
    const body = async () => {
      const rec = this.readRecord();
      if (!rec) {
        this.applyRecord(null);
        return;
      }
      try {
        token = await this.refreshLocked("signout");
      } catch {
        token = rec.accessToken !== null && rec.expiresAt !== null && rec.expiresAt > this.env.now() ? rec.accessToken : null;
      }
      const after = this.readRecord();
      if (!after && token === null) {
        // The refresh already reported that the session does not exist: it is closed on the server.
        alreadyGone = this.state.status === "signedOut";
        return;
      }
      this.signOutLocally(after ?? rec);
    };
    try {
      await this.lock.run(body);
    } catch {
      this.signOutLocally(this.readRecord());
    }
    // Proxy mode without a bearer (no record, e.g. after a failed load, or no valid token):
    // the cookie may exist. The proxy uses it to close the session and then clears it.
    if (token === null && !(proxy && !alreadyGone)) return { serverRevoked: alreadyGone };
    let res: AuthResponse;
    try {
      res = await this.transport.send(
        token === null
          ? { method: "POST", path: "/auth/sign-out" }
          : { method: "POST", path: "/auth/sign-out", accessToken: token },
      );
    } catch {
      return { serverRevoked: false };
    }
    if (res.status >= 200 && res.status < 300) return { serverRevoked: true };
    const err = errorFromResponse(res.status, res.body);
    return { serverRevoked: err.code === "not_logged_in" };
  }

  async getAccount(): Promise<AccountInfo> {
    return checked(readAccount(await this.request("GET", "/auth/account", undefined, { bearer: true })));
  }

  async changePassword(i: { currentPassword: string; newPassword: string }): Promise<void> {
    await this.request(
      "POST",
      "/auth/password/change",
      { currentPassword: i.currentPassword, newPassword: i.newPassword },
      { bearer: true },
    );
  }

  async listSessions(): Promise<SessionInfo[]> {
    const body = await this.request<{ sessions?: unknown }>("GET", "/auth/sessions", undefined, { bearer: true });
    if (!body || !Array.isArray(body.sessions)) throw badResponse(200);
    const current = this.state.status === "signedIn" ? this.state.sessionId : null;
    return body.sessions.map((row: unknown) => {
      const s = row as { [K in keyof SessionInfo]?: unknown } | null;
      if (typeof s?.id !== "string" || typeof s.createdAt !== "string" || typeof s.expiresAt !== "string") throw badResponse(200);
      return {
        id: s.id,
        createdAt: s.createdAt,
        expiresAt: s.expiresAt,
        // An engine from before these fields does not send them.
        lastSeenAt: typeof s.lastSeenAt === "string" ? s.lastSeenAt : s.createdAt,
        device: typeof s.device === "string" ? s.device : "Unknown",
        current: typeof s.current === "boolean" ? s.current : s.id === current,
      };
    });
  }

  async revokeSession(sessionId: string): Promise<void> {
    if (this.state.status === "signedIn" && this.state.sessionId === sessionId) {
      await this.signOut();
      return;
    }
    await this.request("POST", "/auth/sessions/revoke", { sessionId }, { bearer: true });
  }

  async revokeOtherSessions(): Promise<{ revoked: number }> {
    const body = await this.request<{ revoked?: unknown }>("POST", "/auth/sessions/revoke-others", {}, { bearer: true });
    if (typeof body?.revoked !== "number") throw badResponse(200);
    return { revoked: body.revoked };
  }

  /** POST/GET to an `/auth/*` route through the transport, with errors mapped. */
  async request<T = unknown>(
    method: "GET" | "POST",
    path: AuthPath,
    body?: unknown,
    o?: { bearer?: boolean },
  ): Promise<T> {
    let accessToken: string | undefined;
    if (o?.bearer) {
      accessToken = (await this.fetchAccessToken()) ?? undefined;
      if (!accessToken) throw new VitralAuthError("not_logged_in", "NOT_LOGGED_IN", { status: 401 });
    }
    let res: AuthResponse;
    try {
      res = await this.transport.send({ method, path, body, accessToken });
    } catch (error) {
      throw toAuthError(error);
    }
    if (res.status >= 200 && res.status < 300) return res.body as T;
    const err = errorFromResponse(res.status, res.body, res.retryAfter, secretsOf(body, accessToken));
    if (o?.bearer && err.code === "not_logged_in") await this.checkSession();
    throw err;
  }

  // ── VitralClient ──────────────────────────────────────────────────────────

  tokenFetcher(): TokenFetcher {
    return vitralAuthTokenFetcher(this);
  }

  /**
   * `client.setAuth(fetcher)`; called again only when the identity changes (`out` or
   * `in:<sessionId>`), not when the token rotates. A `NOT_LOGGED_IN` or `invalid token` from the
   * WebSocket triggers `checkSession()`. The returned function tears everything down and calls `setAuth(null)`.
   */
  attach(client: VitralClient): () => void {
    const fetcher = this.tokenFetcher();
    let key = identityKey(this.state);
    client.setAuth(fetcher);
    const stopState = this.subscribe((s) => {
      const next = identityKey(s);
      if (next === null || next === key) return;
      const prev = key;
      key = next;
      // From `loading` to the first state: the fetcher was already waiting on `ready()`.
      if (prev !== null) client.setAuth(fetcher);
    });
    const stopErrors = client.onAuthError((message) => {
      if (message === "NOT_LOGGED_IN" || message === "invalid token") void this.checkSession();
    });
    let detached = false;
    return () => {
      if (detached) return;
      detached = true;
      stopState();
      stopErrors();
      client.setAuth(null);
    };
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.clearRefreshTimer();
    this.clearBackoff();
    for (const cleanup of this.cleanups.splice(0)) {
      try {
        cleanup();
      } catch {
        // Keep tearing down.
      }
    }
    // An in-flight refresh still has to broadcast its result: the channel closes when it finishes.
    if (this.busy === 0) this.closeChannel();
    const waiters = this.readyWaiters.splice(0);
    for (const resolve of waiters) resolve(this.state);
  }

  private closeChannel(): void {
    if (this.channelClosed) return;
    this.channelClosed = true;
    this.channel?.close();
  }
}

/**
 * Direct mode, for static SPAs without a server: the refresh token is in `localStorage` by default,
 * where any script on the page can read it. An app with a server should use `createVitralProxyAuth`
 * with `@vitral-dev/auth/server`, which keeps it in an HttpOnly cookie.
 */
export function createVitralAuth(opts: VitralAuthOptions): VitralAuthClient {
  return new VitralAuthClient(opts);
}

/** `client.setAuth(vitralAuthTokenFetcher(auth))`. */
export function vitralAuthTokenFetcher(auth: VitralAuthClient): TokenFetcher {
  return ({ forceRefresh } = { forceRefresh: false }) => auth.fetchAccessToken({ forceRefreshToken: forceRefresh });
}
