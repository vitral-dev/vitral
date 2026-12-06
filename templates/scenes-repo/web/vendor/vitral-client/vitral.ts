export type Json =
  | null
  | boolean
  | number
  | string
  | Json[]
  | { [key: string]: Json };

export type Args = Record<string, Json>;

/**
 * Typed reference to a function. `api.d.ts` (from `vitral codegen`) provides the types;
 * at runtime the name is enough. A plain string still works.
 */
export interface FunctionRef<K extends "query" | "mutation" | "action" = any, A = any, R = any> {
  kind?: K;
  name: string;
  __args?: A;
  __returns?: R;
}

export type FnLike = string | FunctionRef;
export type ArgsOfRef<F> = F extends FunctionRef<any, infer A, any> ? A : Args;
export type ReturnsOfRef<F> = F extends FunctionRef<any, any, infer R> ? R : Json;

export function fnName(ref: FnLike): string {
  return typeof ref === "string" ? ref : ref.name;
}

/**
 * The type of `api.x`: the ref from `api.d.ts` as is. It used to be `T[K] & FunctionRef`, and since
 * `FunctionRef` without parameters is `FunctionRef<any, any, any>`, the intersection turned the args
 * and the result into `any` (`A & any` is `any`). Anything that is not a ref (e.g. `unknown`) stays
 * `FunctionRef`: any args and any result, as before. `api-types.check.ts` tests this.
 */
export type ApiRef<T> = T extends FunctionRef<any, any, any> ? T : FunctionRef;

/**
 * `const api = makeApi<Api>()` with `Api` from `api.d.ts`: `api.listTasks`, `api["crm:add"]`.
 * Each property is `{ name }`.
 */
export function makeApi<T>(): { [K in keyof T]: ApiRef<T[K]> } {
  // One stable ref per name, so it works as a hook dependency.
  const cache = new Map<string, FunctionRef>();
  return new Proxy({} as { [K in keyof T]: ApiRef<T[K]> }, {
    get(_target, prop) {
      if (typeof prop !== "string") return undefined;
      let ref = cache.get(prop);
      if (!ref) {
        ref = Object.freeze({ name: prop });
        cache.set(prop, ref);
      }
      return ref;
    },
  });
}

/** Local view that an optimistic update reads and writes. */
export interface LocalStore {
  getQuery(fn: FnLike, args: Args): Json | undefined;
  setQuery(fn: FnLike, args: Args, value: Json | undefined): void;
}

export type OptimisticUpdate = (store: LocalStore, args: Args) => void;

export interface AuthState {
  isLoading: boolean;
  isAuthenticated: boolean;
}

/** How long before `exp` a new token is requested. */
const REFRESH_LEAD_MS = 30_000;
/** A confirmed optimistic layer is removed even if the query does not change. */
const LAYER_TTL_MS = 2_000;
/** Delay after a `fetchToken` that threw; it doubles on each attempt up to the cap. */
const TOKEN_RETRY_BASE_MS = 500;
const TOKEN_RETRY_CAP_MS = 30_000;

/**
 * Prefix of what `onAuthError` receives when `fetchToken` throws: `could not get the token: <message>`.
 * It is not a rejection from the engine: the session continues and the client asks again on its own.
 */
export const TOKEN_FETCH_FAILED = "could not get the token";

function queryKey(fn: string, args: Args): string {
  return `${fn}\u0000${stableJson(args)}`;
}

function stableJson(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value) ?? "null";
  if (Array.isArray(value)) return `[${value.map(stableJson).join(",")}]`;
  const keys = Object.keys(value as object).filter((k) => (value as Record<string, unknown>)[k] !== undefined).sort();
  return `{${keys.map((k) => `${JSON.stringify(k)}:${stableJson((value as Record<string, unknown>)[k])}`).join(",")}}`;
}

/** A JWT's `exp` in ms, or null if it cannot be read. It verifies nothing: it only schedules the refresh. */
export function jwtExpiryMs(token: string): number | null {
  const part = token.split(".")[1];
  if (!part) return null;
  try {
    const b64 = part.replace(/-/g, "+").replace(/_/g, "/").padEnd(Math.ceil(part.length / 4) * 4, "=");
    const payload = JSON.parse(atob(b64)) as { exp?: unknown };
    return typeof payload.exp === "number" ? payload.exp * 1000 : null;
  } catch {
    return null;
  }
}

/**
 * Opaque position in the commit log. Today the server sends a global number, but the
 * client only stores it, sends it back, and compares it with `commitAfter`, so the format can
 * change (e.g. per-tenant ordering) without affecting users of the library.
 */
export type CommitToken = number;

/** true if `a` is later than `b`. The only place that knows the token format. */
export function commitAfter(a: CommitToken, b: CommitToken): boolean {
  return a > b;
}

interface Layer {
  id: string;
  update: OptimisticUpdate;
  args: Args;
  touched: Set<string>;
  commit?: CommitToken;
  timer?: ReturnType<typeof setTimeout>;
}

type ResultHandler = (result: Json, commit: CommitToken) => void;
type ErrorHandler = (message: string) => void;

interface Subscription {
  id: string;
  fn: string;
  args: Args;
  key: string;
  onResult: ResultHandler;
  onError?: ErrorHandler;
  lastCommit: CommitToken;
  /** Last value from the server. */
  server?: Json;
  hasServer: boolean;
  /** Last delivered value (server + optimistic layers), as JSON. */
  shown?: string;
}

/** Body of the `mutation` message. The key, if any, is fixed when the mutation is created. */
interface MutationPayload {
  type: "mutation";
  id: string;
  fn: string;
  args: Args;
  idempotencyKey?: string;
}

interface PendingMutation {
  resolve: (result: Json) => void;
  reject: (error: Error) => void;
  layer?: Layer;
  /** Already sent over a socket. Only with `queueWhileDisconnected`. */
  sent?: boolean;
  /** Expires if still queued (`queueTimeoutMs`). Anything already sent does not use `queue_timeout`. */
  timer?: ReturnType<typeof setTimeout>;
  /** Name and args at request time: the message is built from these if it is resent later. */
  fn: string;
  args: Args;
  payload: MutationPayload;
  /** `authEpoch` at request time: it is never sent with someone else's session. */
  epoch: number;
  /** The same on every resend. Without it, anything already sent is not retried. */
  idempotencyKey?: string;
  /** Times it went back into the queue after being sent without a response. The cap is 3. */
  resends: number;
}

/**
 * Client options.
 *
 * `queueWhileDisconnected` (off by default): a mutation requested when it cannot be sent (the
 * socket is down, or it is open but authentication is still pending, e.g. a slow `fetchToken`)
 * waits for the reconnect and authentication, goes out in queue order, and resolves the original
 * promise. `maxQueued` and `queueTimeoutMs` also count mutations requested during that
 * authentication. The optimistic layer of a queued mutation stays visible until the mutation is
 * sent and its commit arrives, the deadline expires, or it is rejected.
 *
 * "In order" applies among the mutations still in the queue. Anything already sent without a
 * response goes back to the front, in its original order, only if the server announced
 * `idempotency` and the session did not change.
 *
 * With the option (or if the caller passes `idempotencyKey`), every mutation carries a key.
 * It comes from `randomUUID`, or 32 hex chars from `getRandomValues` if that does not exist. If
 * neither exists, that mutation is sent without a key and is not resent. If the server announced
 * `idempotency` in `authenticated`, anything already sent without a response is resent with the
 * same key, at most 3 times, as long as the session does not change. If it did not announce it,
 * or the session changed, it is rejected with `VitralMutationError` (`disconnected`,
 * `maybeApplied: true`): an old server would ignore the key and apply it twice. A resend still
 * queued when `queueTimeoutMs` expires is rejected the same way (`disconnected`,
 * `maybeApplied: true`) and its optimistic layer is removed. A full queue, the deadline of
 * something never sent, and a session change for something never sent all reject with
 * `maybeApplied: false`.
 *
 * Without the option, a disconnect is still a plain `Error("disconnected")` and is not retried,
 * even if the call carries `idempotencyKey`.
 */
export interface VitralClientOptions {
  queueWhileDisconnected?: boolean;
  /**
   * Cap on waiting mutations (socket down or authentication still pending).
   * Defaults to 100; the next one is rejected. A non-finite value uses the default.
   */
  maxQueued?: number;
  /**
   * Deadline for what is still queued: anything never sent (`queue_timeout`) and a resend
   * that was already sent (`disconnected`, `maybeApplied: true`). Also applies while authenticating.
   * Defaults to 30 s. A non-finite value uses the default; otherwise it is clamped to 1…2³¹−1 ms.
   */
  queueTimeoutMs?: number;
}

export type VitralMutationErrorCode =
  | "disconnected"
  | "queue_full"
  | "queue_timeout"
  | "session_changed"
  | "replay_unavailable";

/**
 * What the engine responds to the replay of a `{ custom }` mutation with `idempotencyKey` (`REPLAY_CUSTOM`
 * in `src/access.rs`: if one changes, change the other). The key was stored because the mutation
 * committed, but the engine does not return the result: it has no way to check the caller's access.
 */
export const REPLAY_CUSTOM = "replay not available: custom access";

/**
 * Error of a mutation with `queueWhileDisconnected`, or a replay the engine does not return
 * (`replay_unavailable`).
 * `maybeApplied` is true if it was already sent and no response came, and always for
 * `replay_unavailable` (the mutation was applied with that key, but its result is not returned; it is
 * not resent). Without the option, a disconnect is still a plain `Error("disconnected")`.
 */
export class VitralMutationError extends Error {
  readonly maybeApplied: boolean;
  readonly code: VitralMutationErrorCode;

  constructor(message: string, code: VitralMutationErrorCode, maybeApplied: boolean) {
    super(message);
    this.name = "VitralMutationError";
    this.code = code;
    this.maybeApplied = maybeApplied;
  }
}

/**
 * A query that failed (no access, the handler threw, invalid arguments, a tenant limit, …).
 * `useQuery` throws it during render, toward the nearest error boundary.
 */
export class VitralQueryError extends Error {
  /** Name of the registered function. */
  readonly fn: string;

  constructor(message: string, fn: string) {
    super(message);
    this.name = "VitralQueryError";
    this.fn = fn;
  }
}

/**
 * Errors of the socket session, not of the query: the engine sends them to every subscription when the
 * credential is no longer valid. `onAuthError` and the auth state report them; when the credential
 * changes (`setAuth`) everything subscribes again. Same texts as `src/server.rs` and `src/subscribe.rs`.
 */
const SESSION_ERRORS = new Set(["NOT_LOGGED_IN", "not authenticated", "token expired", "invalid token", "invalid key"]);

export function isSessionError(message: string): boolean {
  return SESSION_ERRORS.has(message);
}

interface QueuedMutation {
  id: string;
  payload: MutationPayload;
  /** `authEpoch` when queued: one user's mutation is never sent with another user's session. */
  epoch: number;
}

interface ServerResult {
  type: "result";
  id: string;
  commit: CommitToken;
  result: Json;
}

interface ServerMutationOk {
  type: "mutation_ok";
  id: string;
  commit: CommitToken;
  result: Json;
}

interface ServerError {
  type: "error";
  id: string;
  message: string;
}

interface ServerAuthenticated {
  type: "authenticated";
  id: string;
  identity: Json;
  /** The server stores `idempotencyKey`, so a resend does not apply twice. */
  idempotency?: boolean;
}

type ServerMessage = ServerResult | ServerMutationOk | ServerError | ServerAuthenticated;

const RECONNECT_BASE_MS = 400;
/**
 * The engine's close of a socket that did not authenticate in time (`VITRAL_WS_AUTH_TIMEOUT_SECS`):
 * code 1008 with this reason. Without a credential, reconnecting would only repeat the close.
 */
const AUTH_TIMEOUT_CODE = 1008;
const AUTH_TIMEOUT_REASON = "not authenticated";
const RECONNECT_CAP_MS = 2000;
/** Cap of `setTimeout` (2³¹−1). A longer delay fires the timer immediately. */
const MAX_TIMER_MS = 2_147_483_647;
const DEFAULT_MAX_QUEUED = 100;
const DEFAULT_QUEUE_TIMEOUT_MS = 30_000;
/** One original send plus this many resends at most. After that, `maybeApplied`. */
const MAX_RESENDS = 3;

/** `NaN` and `Infinity` are not usable: `Math.max(1, NaN)` is `NaN`, which breaks the timer or the cap. */
function finiteOr(value: number | undefined, fallback: number): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

/**
 * 128 bits for `idempotencyKey`. `randomUUID` does not exist in an insecure context,
 * in React Native, or in old Safari: there it uses 32 hex chars from `getRandomValues`.
 * If neither exists, there is no key and that mutation is not resent.
 * Tests replace the source without touching `globalThis.crypto` (the WebSocket uses it).
 */
let readKeyCrypto: () => Crypto | undefined = () => globalThis.crypto;

export function setKeyCryptoForTests(read: (() => Crypto | undefined) | undefined): void {
  readKeyCrypto = read ?? (() => globalThis.crypto);
}

function newIdempotencyKey(): string | undefined {
  const webCrypto = readKeyCrypto();
  if (!webCrypto) return undefined;
  if (typeof webCrypto.randomUUID === "function") return webCrypto.randomUUID();
  if (typeof webCrypto.getRandomValues !== "function") return undefined;
  const bytes = new Uint8Array(16);
  webCrypto.getRandomValues(bytes);
  let hex = "";
  for (const byte of bytes) hex += byte.toString(16).padStart(2, "0");
  return hex;
}

function copyArgs(args: Args): Args {
  return JSON.parse(JSON.stringify(args)) as Args;
}

function httpOrigin(wsUrl: string): string {
  const url = new URL(wsUrl);
  url.protocol = url.protocol === "wss:" ? "https:" : "http:";
  url.pathname = "";
  url.search = "";
  url.hash = "";
  return url.origin;
}

/**
 * Browser client. It speaks the Vitral WebSocket protocol and discards a `result`
 * whose commit is less than or equal to the last one applied to that subscription.
 */
export type TokenFetcher = (opts?: { forceRefresh: boolean }) => Promise<string | null> | string | null;

export class VitralClient {
  private readonly url: string;
  private seq = 0;
  private generation = 0;
  private attempt = 0;
  private ws: WebSocket | null = null;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private readonly subs = new Map<string, Subscription>();
  private readonly pending = new Map<string, PendingMutation>();
  private readonly queue: QueuedMutation[] = [];
  private fetchToken: TokenFetcher | null = null;
  private authEpoch = 0;
  private authPending = false;
  private layers: Layer[] = [];
  private authId: string | null = null;
  private authSentToken = false;
  private authState: AuthState = { isLoading: false, isAuthenticated: false };
  private readonly authListeners = new Set<(state: AuthState) => void>();
  private readonly authErrorListeners = new Set<(message: string) => void>();
  private refreshTimer: ReturnType<typeof setTimeout> | null = null;
  /**
   * No credential: the engine closed with 1008 `not authenticated` and there was no `fetchToken`, or
   * this connection's one returned `null`. No other socket is opened until there is one (`setAuth`
   * with a `fetchToken`, or that `fetchToken` starts returning a token: it is asked again with
   * growing backoff, without a socket).
   */
  private parked = false;
  private parkTimer: ReturnType<typeof setTimeout> | null = null;
  private parkAttempt = 0;
  /** This connection's `authenticate` was sent with `token: null` (no session). */
  private sentNullToken = false;

  private readonly queueWhileDisconnected: boolean;
  private readonly maxQueued: number;
  private readonly queueTimeoutMs: number;
  /** This connection's `authenticated` said it accepts keys. */
  private serverIdempotency = false;
  /** This connection's `authenticated` has already arrived. */
  private ackSeen = false;

  constructor(url: string, opts: VitralClientOptions = {}) {
    this.url = url;
    this.queueWhileDisconnected = opts.queueWhileDisconnected === true;
    this.maxQueued = Math.max(1, finiteOr(opts.maxQueued, DEFAULT_MAX_QUEUED));
    const timeout = finiteOr(opts.queueTimeoutMs, DEFAULT_QUEUE_TIMEOUT_MS);
    this.queueTimeoutMs = Math.min(MAX_TIMER_MS, Math.max(1, timeout));
  }

  /**
   * WebSocket credential. The engine runs nothing without it.
   * In the browser, `fetchToken` returns the user's JWT (Clerk, Auth0, …); it is requested
   * on every connection. With the connection open, changing it resubscribes everything with the new identity.
   * `null` means "no session" (it closes the socket's session). If the token could not be obtained (a
   * network drop while renewing), it should throw: the session stays as it was and it is retried with
   * growing backoff.
   */
  setAuth(fetchToken: TokenFetcher | null): void {
    this.fetchToken = fetchToken;
    const epoch = ++this.authEpoch;
    this.clearRefresh();
    this.sentNullToken = false;
    // Parked without a credential: with a `fetchToken` it reconnects further down; with `null`
    // it stays without a socket and stops asking.
    const resume = this.parked && fetchToken !== null;
    if (resume) this.unpark();
    else this.clearParkTimer();
    // Unsent queued mutations belonged to the previous session: they are rejected, not sent with the new one.
    this.dropStaleQueue(epoch);
    // A late `authenticated` for the previous credential no longer counts.
    this.authId = null;
    this.authSentToken = false;
    // The optimistic layers belonged to the previous session.
    if (this.layers.length > 0) {
      for (const layer of this.layers) if (layer.timer) clearTimeout(layer.timer);
      this.layers = [];
      for (const pending of this.pending.values()) pending.layer = undefined;
      this.recompute();
    }
    this.setAuthState(fetchToken ? { isLoading: true, isAuthenticated: false } : { isLoading: false, isAuthenticated: false });
    if (resume) {
      if (this.wantsConnection()) this.ensureConnected();
      return;
    }
    const ws = this.ws;
    if (ws?.readyState !== WebSocket.OPEN) return;
    // Nothing is sent until the engine has the new credential: anything in between would go with the old one.
    this.reauthenticate(ws, epoch, false);
  }

  /**
   * The server drops every subscription on each `authenticate` (also when renewing the
   * JWT) and when the token expires (`token expired`). So always: new ids (an earlier `result` or
   * `error` still in flight is not applied), nothing is sent until the credential arrives, and
   * then everything subscribes again.
   */
  private reauthenticate(ws: WebSocket, epoch: number, forceRefresh: boolean): void {
    this.authPending = true;
    // Another identity (`setAuth`): the previous one's subscriptions are dropped right away. When
    // renewing the JWT of the same session (`forceRefresh`), subscriptions are renewed right before
    // sending the new token: if `fetchToken` fails and is retried, they stay up to date with the
    // previous token while it is still valid.
    if (!forceRefresh) this.renewSubscriptions(ws);
    const renew = forceRefresh ? () => this.renewSubscriptions(ws) : undefined;
    void this.authenticate(ws, this.generation, epoch, forceRefresh, renew).then((ok) => {
      if (ok) this.flushAfterAuth(ws);
    });
  }

  /** New ids for every subscription: anything arriving with the old id is no longer applied. */
  private renewSubscriptions(ws: WebSocket): void {
    for (const sub of [...this.subs.values()]) {
      ws.send(JSON.stringify({ type: "unsubscribe", id: sub.id }));
      this.subs.delete(sub.id);
      sub.id = `s${++this.seq}`;
      sub.lastCommit = -1;
      this.subs.set(sub.id, sub);
    }
  }

  private dropStaleQueue(epoch: number): void {
    const keep: QueuedMutation[] = [];
    let dropped = false;
    for (const item of this.queue.splice(0, this.queue.length)) {
      if (item.epoch === epoch) {
        keep.push(item);
        continue;
      }
      const pending = this.pending.get(item.id);
      if (!pending) continue;
      // It was already sent and may have been applied. This is not the "never sent" rejection.
      if (pending.resends > 0) {
        dropped = this.rejectApplied(item.id, pending) || dropped;
        continue;
      }
      const message = "the session changed before sending the mutation";
      // With the option off, the rejection is still a plain Error: the option does not change that contract.
      const error = this.queueWhileDisconnected
        ? new VitralMutationError(message, "session_changed", false)
        : new Error(message);
      this.rejectUnsent(item.id, pending, error);
    }
    this.queue.push(...keep);
    if (dropped) this.recompute();
  }

  /** Sends what is queued for the current session; anything from another session is rejected. */
  private flushQueue(ws: WebSocket): void {
    this.dropStaleQueue(this.authEpoch);
    // A resend waits for this connection's `authenticated`, and anything never sent does not
    // jump ahead of it: otherwise the queue order would be reversed.
    const hold =
      this.fetchToken !== null &&
      !this.ackSeen &&
      this.queue.some((item) => (this.pending.get(item.id)?.resends ?? 0) > 0);
    if (hold) return;
    const queued = this.queue.splice(0, this.queue.length);
    let dropped = false;
    for (const item of queued) {
      const pending = this.pending.get(item.id);
      if (!pending) continue;
      if (pending.resends > 0 && !this.serverIdempotency) {
        dropped = this.rejectApplied(item.id, pending) || dropped;
        continue;
      }
      this.markSent(pending);
      ws.send(JSON.stringify(item.payload));
    }
    if (dropped) this.recompute();
  }

  clearAuth(): void {
    this.setAuth(null);
  }

  /** `{ isLoading, isAuthenticated }`. Returns a function to stop listening. */
  onAuthChange(listener: (state: AuthState) => void): () => void {
    this.authListeners.add(listener);
    listener(this.authState);
    return () => {
      this.authListeners.delete(listener);
    };
  }

  getAuthState(): AuthState {
    return this.authState;
  }

  /**
   * Notifies when the engine rejects the credential: the `error` for the current `authenticate`
   * (`NOT_LOGGED_IN`, `invalid token`, …) and any `error` with `NOT_LOGGED_IN` (a subscription
   * or a mutation from a closed session). Nothing else changes: the subscription still gets its
   * `onError` and is not retried on its own. It also notifies every time `fetchToken` throws
   * (`could not get the token: …`, see `TOKEN_FETCH_FAILED`): that does not close the session and
   * the client retries on its own. Returns a function to stop listening.
   */
  onAuthError(listener: (message: string) => void): () => void {
    this.authErrorListeners.add(listener);
    return () => {
      this.authErrorListeners.delete(listener);
    };
  }

  private emitAuthError(message: string): void {
    for (const listener of [...this.authErrorListeners]) {
      try {
        listener(message);
      } catch {
        // A listener that throws does not stop the others or the client.
      }
    }
  }

  private setAuthState(next: AuthState): void {
    if (next.isLoading === this.authState.isLoading && next.isAuthenticated === this.authState.isAuthenticated) return;
    this.authState = next;
    for (const listener of [...this.authListeners]) listener(next);
  }

  private clearRefresh(): void {
    if (this.refreshTimer) {
      clearTimeout(this.refreshTimer);
      this.refreshTimer = null;
    }
  }

  /** Before the JWT expires, requests a new one and re-authenticates on the same socket. */
  private scheduleRefresh(token: string, epoch: number): void {
    this.clearRefresh();
    const exp = jwtExpiryMs(token);
    if (exp === null) return;
    // A short-lived token (less than two lead times) is renewed at half its lifetime, never in a loop.
    const remaining = exp - Date.now();
    const want = remaining > 2 * REFRESH_LEAD_MS ? remaining - REFRESH_LEAD_MS : Math.max(remaining / 2, 1_000);
    // setTimeout does not accept more than 2^31−1 ms: a long-lived token is rescheduled in steps.
    const delay = Math.min(want, MAX_TIMER_MS);
    this.refreshTimer = setTimeout(() => {
      this.refreshTimer = null;
      if (epoch !== this.authEpoch) return;
      if (delay < want) {
        this.scheduleRefresh(token, epoch);
        return;
      }
      const ws = this.ws;
      if (ws?.readyState !== WebSocket.OPEN) return;
      // An authentication is already in progress (a `token expired` that arrived before this timer,
      // e.g. when a tab or laptop wakes up): that one sends the new token and reschedules. Another one
      // would request the token twice and spend another `authenticate` from the per-minute cap.
      if (this.authPending) return;
      this.reauthenticate(ws, epoch, true);
    }, delay);
  }

  /**
   * Sends `authenticate` if the connection and the `setAuth` call are still the current ones.
   * A `fetchToken` that returns `null` means "no session": `token: null` is sent and the engine closes it.
   * One that throws means "could not get it" (the network while renewing): nothing is sent, the session
   * state does not change (the previous token stays valid in the engine until its `exp`), `onAuthError`
   * receives `could not get the token: …`, and it is requested again with growing backoff (0.5 s,
   * doubling up to 30 s) as long as the connection and the `setAuth` call remain current.
   */
  private async authenticate(
    ws: WebSocket,
    generation: number,
    epoch: number,
    forceRefresh = false,
    beforeSend?: () => void,
  ): Promise<boolean> {
    const fetchToken = this.fetchToken;
    const current = () =>
      epoch === this.authEpoch && generation === this.generation && ws.readyState === WebSocket.OPEN;
    let token: string | null = null;
    for (let attempt = 0; ; attempt++) {
      try {
        token = fetchToken ? await fetchToken({ forceRefresh }) : null;
        break;
      } catch (error) {
        if (!current()) return false;
        this.emitAuthError(`${TOKEN_FETCH_FAILED}: ${error instanceof Error ? error.message : String(error)}`);
        const delay = Math.min(TOKEN_RETRY_CAP_MS, TOKEN_RETRY_BASE_MS * 2 ** attempt);
        await new Promise((resolve) => setTimeout(resolve, delay));
        // A listener that called `setAuth`, or a close in the meantime, stops the retries.
        if (!current()) return false;
      }
    }
    if (!current()) return false;
    beforeSend?.();
    const id = `a${++this.seq}`;
    this.authId = id;
    this.authSentToken = token !== null;
    this.sentNullToken = token === null;
    ws.send(JSON.stringify({ type: "authenticate", id, token }));
    this.authPending = false;
    if (token) this.scheduleRefresh(token, epoch);
    return true;
  }

  private flushAfterAuth(ws: WebSocket): void {
    for (const sub of this.subs.values()) {
      ws.send(JSON.stringify({ type: "subscribe", id: sub.id, fn: sub.fn, args: sub.args }));
    }
    this.flushQueue(ws);
  }

  subscribe(fn: string, args: Args, onResult: ResultHandler, onError?: ErrorHandler): () => void {
    const copied = copyArgs(args);
    const sub: Subscription = {
      id: `s${++this.seq}`,
      fn,
      args: copied,
      key: queryKey(fn, copied),
      onResult,
      onError,
      lastCommit: -1,
      hasServer: false,
    };
    this.subs.set(sub.id, sub);
    this.ensureConnected();
    this.sendSubscribe(sub);
    return () => {
      // The id may have changed with `setAuth`.
      if (this.subs.get(sub.id) !== sub) return;
      this.subs.delete(sub.id);
      this.send({ type: "unsubscribe", id: sub.id });
      // With queued mutations the timer stays: if it were cancelled here, nobody would reschedule it
      // and the queue would sit until `queueTimeoutMs` expires.
      if (!this.wantsConnection() && this.timer) {
        clearTimeout(this.timer);
        this.timer = null;
      }
      if (!this.wantsConnection()) this.clearParkTimer();
    };
  }

  /**
   * With `optimisticUpdate`, local queries change immediately. The layer is removed if the
   * mutation fails, or when the queries it touched bring a commit ≥ the mutation's.
   * When queued (`queueWhileDisconnected`), it stays visible until that commit, the deadline, or the rejection.
   * If the promise rejects with `VitralMutationError`, `maybeApplied` tells whether it had already been sent;
   * `useMutation` returns this same promise.
   */
  mutation(
    fn: string,
    args: Args,
    opts?: { optimisticUpdate?: OptimisticUpdate; idempotencyKey?: string },
  ): Promise<Json> {
    const id = `m${++this.seq}`;
    // First what can throw (non-serializable args); the layer is added after.
    const argsCopy = copyArgs(args);
    const idempotencyKey =
      opts?.idempotencyKey !== undefined
        ? opts.idempotencyKey
        : this.queueWhileDisconnected
          ? newIdempotencyKey()
          : undefined;
    const payload: MutationPayload = { type: "mutation", id, fn, args: argsCopy };
    if (idempotencyKey !== undefined) payload.idempotencyKey = idempotencyKey;
    let layer: Layer | undefined;
    if (opts?.optimisticUpdate) {
      layer = { id, update: opts.optimisticUpdate, args: copyArgs(args), touched: new Set() };
      this.layers.push(layer);
      this.recompute();
    }
    return new Promise((resolve, reject) => {
      const pending: PendingMutation = {
        resolve,
        reject,
        layer,
        fn,
        args: argsCopy,
        payload,
        epoch: this.authEpoch,
        idempotencyKey,
        resends: 0,
      };
      if (this.queueWhileDisconnected && this.queue.length >= this.maxQueued) {
        this.rejectUnsent(
          id,
          pending,
          new VitralMutationError(`mutation queue full (${this.maxQueued})`, "queue_full", false),
        );
        return;
      }
      if (this.parked) {
        // Without a credential the engine would not run it: the same error it would give, without opening a socket.
        this.rejectUnsent(id, pending, new Error("not authenticated"));
        return;
      }
      this.pending.set(id, pending);
      this.ensureConnected();
      // With the queue active, new mutations do not jump ahead of queued ones.
      const canSend =
        this.ws?.readyState === WebSocket.OPEN && !this.authPending && !(this.queueWhileDisconnected && this.queue.length > 0);
      if (canSend) {
        this.markSent(pending);
        this.ws!.send(JSON.stringify(payload));
      } else {
        this.queue.push({ id, payload, epoch: pending.epoch });
        this.armQueueTimeout(id, pending);
      }
    });
  }

  private markSent(pending: PendingMutation): void {
    pending.sent = true;
    if (pending.timer) {
      clearTimeout(pending.timer);
      pending.timer = undefined;
    }
  }

  /** Deadline for what is still queued, including a resend. With the option off, there is no timer. */
  private armQueueTimeout(id: string, pending: PendingMutation): void {
    if (!this.queueWhileDisconnected) return;
    if (pending.timer) clearTimeout(pending.timer);
    pending.timer = setTimeout(() => this.expireQueued(id), this.queueTimeoutMs);
  }

  /**
   * Rejects a mutation that was not sent: clears the deadline, removes it from the queue and from
   * `pending`, removes the optimistic layer, and rejects. Anything already sent does not go through here.
   */
  private rejectUnsent(id: string, pending: PendingMutation, error: Error): void {
    if (pending.timer) {
      clearTimeout(pending.timer);
      pending.timer = undefined;
    }
    const index = this.queue.findIndex((item) => item.id === id);
    if (index >= 0) this.queue.splice(index, 1);
    this.pending.delete(id);
    if (pending.layer && this.dropLayer(pending.layer)) this.recompute();
    pending.reject(error);
  }

  /**
   * A mutation still queued when the deadline expires is rejected. If it was already sent
   * (`resends > 0`), it may have been applied: `disconnected` and `maybeApplied`, not `queue_timeout`.
   * If it is in flight (`sent`), it is left alone.
   */
  private expireQueued(id: string): void {
    const pending = this.pending.get(id);
    if (!pending || pending.sent) return;
    if (pending.resends > 0) {
      const index = this.queue.findIndex((item) => item.id === id);
      if (index >= 0) this.queue.splice(index, 1);
      const dropped = this.rejectApplied(id, pending);
      if (dropped) this.recompute();
      return;
    }
    this.rejectUnsent(
      id,
      pending,
      new VitralMutationError(`mutation not sent after ${this.queueTimeoutMs} ms`, "queue_timeout", false),
    );
  }

  async uploadFile(fileId: string, token: string, body: BodyInit): Promise<void> {
    const response = await fetch(`${httpOrigin(this.url)}/files/${encodeURIComponent(fileId)}`, {
      method: "POST",
      headers: { Authorization: `Bearer ${token}` },
      body,
    });
    if (!response.ok) {
      throw new Error(`upload ${response.status}`);
    }
  }

  private ensureConnected(): void {
    if (this.parked) {
      this.pollCredential();
      return;
    }
    const ws = this.ws;
    if (
      ws &&
      (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)
    ) {
      return;
    }
    this.connect();
  }

  private connect(): void {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    // The previous close already decided whether to requeue: it saw that server's flag.
    // This connection waits for its own `authenticated` before resending.
    this.ackSeen = false;
    this.serverIdempotency = false;
    this.sentNullToken = false;
    const generation = ++this.generation;
    this.authPending = false;
    const ws = new WebSocket(this.url);
    this.ws = ws;
    let closed = false;

    ws.addEventListener("open", async () => {
      if (generation !== this.generation) {
        ws.close();
        return;
      }
      this.attempt = 0;
      // `authenticate` goes first: the engine processes messages in order.
      if (this.fetchToken) {
        this.authPending = true;
        if (!(await this.authenticate(ws, generation, this.authEpoch))) return;
        this.flushAfterAuth(ws);
        return;
      }
      for (const sub of this.subs.values()) {
        ws.send(
          JSON.stringify({
            type: "subscribe",
            id: sub.id,
            fn: sub.fn,
            args: sub.args,
          }),
        );
      }
      this.flushQueue(ws);
    });

    ws.addEventListener("message", (event) => {
      if (generation !== this.generation) return;
      const data = (event as MessageEvent).data;
      if (typeof data !== "string") return;
      this.onMessage(data);
    });

    const onClose = (event: Event) => {
      if (closed || generation !== this.generation) return;
      closed = true;
      if (this.ws === ws) this.ws = null;
      const { code, reason } = event as CloseEvent;
      // The engine closed because there was no credential. With one that was just late (a slow
      // `fetchToken`, or one that throws) it does reconnect, as after a network drop.
      if (
        code === AUTH_TIMEOUT_CODE &&
        reason === AUTH_TIMEOUT_REASON &&
        (this.fetchToken === null || this.sentNullToken)
      ) {
        this.parked = true;
        this.parkAttempt = 0;
      }
      this.rejectInFlight();
      this.scheduleReconnect();
    };
    ws.addEventListener("close", onClose);
  }

  private clearParkTimer(): void {
    if (this.parkTimer) {
      clearTimeout(this.parkTimer);
      this.parkTimer = null;
    }
  }

  private unpark(): void {
    this.parked = false;
    this.parkAttempt = 0;
    this.clearParkTimer();
  }

  /**
   * Parked with a `fetchToken` that returned `null`: it is asked again, without a socket, using
   * the token retry backoff (0.5 s, doubling up to 30 s). It connects on the first token.
   * Without `fetchToken` there is nobody to ask: it waits for `setAuth`.
   */
  private pollCredential(): void {
    if (!this.parked || this.parkTimer || !this.fetchToken || !this.wantsConnection()) return;
    const fetchToken = this.fetchToken;
    const epoch = this.authEpoch;
    const delay = Math.min(TOKEN_RETRY_CAP_MS, TOKEN_RETRY_BASE_MS * 2 ** this.parkAttempt);
    this.parkAttempt += 1;
    this.parkTimer = setTimeout(async () => {
      this.parkTimer = null;
      if (!this.parked || epoch !== this.authEpoch) return;
      let token: string | null = null;
      try {
        token = await fetchToken({ forceRefresh: false });
      } catch {
        token = null;
      }
      // A `setAuth` in the meantime has already decided.
      if (!this.parked || epoch !== this.authEpoch) return;
      if (token) {
        this.unpark();
        if (this.wantsConnection()) this.connect();
        return;
      }
      this.pollCredential();
    }, delay);
  }

  /** Whether anything justifies reconnecting: subscriptions or waiting mutations. */
  private wantsConnection(): boolean {
    return this.subs.size > 0 || (this.queueWhileDisconnected && this.queue.length > 0);
  }

  private scheduleReconnect(): void {
    if (this.parked) {
      this.pollCredential();
      return;
    }
    if (!this.wantsConnection() || this.timer) return;
    const delay = Math.min(RECONNECT_CAP_MS, RECONNECT_BASE_MS * 2 ** this.attempt);
    this.attempt += 1;
    this.timer = setTimeout(() => {
      this.timer = null;
      if (!this.wantsConnection()) return;
      this.connect();
    }, delay);
  }

  private rejectInFlight(): void {
    if (this.queueWhileDisconnected) {
      this.rejectSentKeepQueued();
      return;
    }
    this.queue.length = 0;
    const waiting = [...this.pending.values()];
    this.pending.clear();
    const error = new Error("disconnected");
    let dropped = false;
    for (const item of waiting) {
      if (item.layer) dropped = this.dropLayer(item.layer) || dropped;
      item.reject(error);
    }
    if (dropped) this.recompute();
  }

  /**
   * Can something that was already sent without a response be sent again?
   * It needs a key, the same session, a server that announced `idempotency`, and fewer than 3 resends.
   */
  private canResend(pending: PendingMutation): boolean {
    return (
      pending.idempotencyKey !== undefined &&
      pending.epoch === this.authEpoch &&
      this.serverIdempotency &&
      pending.resends < MAX_RESENDS
    );
  }

  /** Already sent, no response: `maybeApplied`. Returns whether it removed an optimistic layer. */
  private rejectApplied(id: string, pending: PendingMutation): boolean {
    this.pending.delete(id);
    if (pending.timer) {
      clearTimeout(pending.timer);
      pending.timer = undefined;
    }
    const dropped = pending.layer ? this.dropLayer(pending.layer) : false;
    pending.reject(new VitralMutationError("disconnected", "disconnected", true));
    return dropped;
  }

  /**
   * With `queueWhileDisconnected`: anything never sent stays in the queue (with its optimistic layer).
   * Anything sent without a response is rejected with `maybeApplied`, unless `canResend` allows it:
   * then it goes back to the front of the queue, in the original order, ahead of what was already queued.
   * The deadline is re-armed: if the client stays disconnected, it does not hold the layer and
   * its `maxQueued` slot forever. When it expires it is `maybeApplied`, not `queue_timeout`.
   */
  private rejectSentKeepQueued(): void {
    const resend: QueuedMutation[] = [];
    let dropped = false;
    for (const [id, item] of [...this.pending]) {
      if (!item.sent) continue;
      if (this.canResend(item)) {
        item.sent = false;
        item.resends += 1;
        resend.push({ id, payload: item.payload, epoch: item.epoch });
        this.armQueueTimeout(id, item);
        continue;
      }
      dropped = this.rejectApplied(id, item) || dropped;
    }
    const resendIds = new Set(resend.map((item) => item.id));
    const keep = this.queue.filter((item) => this.pending.has(item.id) && !resendIds.has(item.id));
    this.queue.length = 0;
    // Resends first (original order), then whatever was never sent.
    this.queue.push(...resend, ...keep);
    if (dropped) this.recompute();
  }

  private sendSubscribe(sub: Subscription): void {
    if (this.ws?.readyState !== WebSocket.OPEN || this.authPending) return;
    this.ws.send(
      JSON.stringify({
        type: "subscribe",
        id: sub.id,
        fn: sub.fn,
        args: sub.args,
      }),
    );
  }

  private send(message: { type: string; id: string }): void {
    if (this.ws?.readyState !== WebSocket.OPEN) return;
    this.ws.send(JSON.stringify(message));
  }

  private onMessage(text: string): void {
    let message: ServerMessage;
    try {
      message = JSON.parse(text) as ServerMessage;
    } catch {
      return;
    }
    if (!message || typeof message !== "object" || typeof message.id !== "string") return;

    if (message.type === "result") {
      const sub = this.subs.get(message.id);
      if (!sub) return;
      if (typeof message.commit !== "number" || !commitAfter(message.commit, sub.lastCommit)) return;
      sub.lastCommit = message.commit;
      sub.server = message.result;
      sub.hasServer = true;
      this.retireLayers();
      this.recompute();
      return;
    }

    if (message.type === "authenticated") {
      if (message.id !== this.authId) return;
      this.ackSeen = true;
      this.serverIdempotency = message.idempotency === true;
      this.setAuthState({ isLoading: false, isAuthenticated: this.authSentToken });
      const ws = this.ws;
      if (
        ws?.readyState === WebSocket.OPEN &&
        this.queue.some((item) => (this.pending.get(item.id)?.resends ?? 0) > 0)
      ) {
        this.flushQueue(ws);
      }
      return;
    }

    if (message.type === "mutation_ok") {
      const pending = this.pending.get(message.id);
      if (!pending) return;
      this.pending.delete(message.id);
      if (pending.layer) {
        const layer = pending.layer;
        layer.commit = message.commit;
        layer.timer = setTimeout(() => {
          if (this.dropLayer(layer)) this.recompute();
        }, LAYER_TTL_MS);
        this.retireLayers();
        this.recompute();
      }
      pending.resolve(message.result);
      return;
    }

    if (message.type === "error") {
      if (message.id === this.authId) {
        // Token rejected: not retried automatically; `setAuth` or the next reconnect requests it again.
        this.clearRefresh();
        this.setAuthState({ isLoading: false, isAuthenticated: false });
        this.emitAuthError(message.message || "error");
        return;
      }
      this.onErrorFrame(message);
      // After `onError` and the rejection, so a listener that calls `setAuth` does not change their id.
      if (message.message === "NOT_LOGGED_IN") this.emitAuthError(message.message);
    }
  }

  /** An `error` that is not for the current `authenticate`: a subscription or a mutation. */
  private onErrorFrame(message: ServerError): void {
    const sub = this.subs.get(message.id);
    const pending = sub ? undefined : this.pending.get(message.id);
    // The JWT expired: the engine already dropped every subscription on this connection, including
    // those that have not reported yet. Sending only `authenticate` left the session alive with no
    // queries. `reauthenticate` renews them and requests them again with the new token. One notice
    // arrives per subscription: while the token is being fetched (`authPending`) it does not
    // authenticate again, and one that arrives later carries an already renewed id that is not in `subs`.
    if (message.message === "token expired" && (sub || pending) && this.fetchToken) {
      const ws = this.ws;
      if (!this.authPending && ws?.readyState === WebSocket.OPEN) this.reauthenticate(ws, this.authEpoch, true);
      // The subscription did not fail: it comes back on its own when the new token arrives (with
      // `authPending`, the authentication in progress requests it again when it finishes).
      if (sub) return;
    }
    if (sub) {
      sub.onError?.(message.message || "error");
      return;
    }
    if (!pending) return;
    this.pending.delete(message.id);
    if (pending.layer && this.dropLayer(pending.layer)) this.recompute();
    // Final response, with or without `queueWhileDisconnected`: it is not resent.
    pending.reject(
      message.message === REPLAY_CUSTOM
        ? new VitralMutationError(message.message, "replay_unavailable", true)
        : new Error(message.message || "error"),
    );
  }

  private dropLayer(layer: Layer): boolean {
    const at = this.layers.indexOf(layer);
    if (at < 0) return false;
    if (layer.timer) clearTimeout(layer.timer);
    this.layers.splice(at, 1);
    return true;
  }

  /** A confirmed layer is removed once every query it touched has caught up to its commit. */
  private retireLayers(): void {
    for (const layer of [...this.layers]) {
      if (layer.commit === undefined) continue;
      const commit = layer.commit;
      const caught = [...layer.touched].every((key) =>
        [...this.subs.values()].filter((s) => s.key === key).every((s) => !commitAfter(commit, s.lastCommit)),
      );
      if (caught) this.dropLayer(layer);
    }
  }

  /** Server value plus the optimistic layers, in order; delivers only what changed. */
  private recompute(): void {
    const view = new Map<string, Json | undefined>();
    // Several subscriptions to the same query: the one with the newest commit wins.
    const newest = new Map<string, CommitToken>();
    for (const sub of this.subs.values()) {
      const seen = newest.get(sub.key);
      if (!sub.hasServer || (seen !== undefined && !commitAfter(sub.lastCommit, seen))) continue;
      newest.set(sub.key, sub.lastCommit);
      view.set(sub.key, sub.server);
    }
    for (const layer of this.layers) {
      // The layer's writes go to a draft, so if `update` throws nothing is left half-applied.
      const draft = new Map<string, Json | undefined>();
      const touched = new Set<string>();
      const store: LocalStore = {
        getQuery: (fn, args) => {
          const key = queryKey(fnName(fn), copyArgs(args));
          const value = draft.has(key) ? draft.get(key) : view.get(key);
          return value === undefined ? undefined : (JSON.parse(JSON.stringify(value)) as Json);
        },
        setQuery: (fn, args, value) => {
          const key = queryKey(fnName(fn), copyArgs(args));
          touched.add(key);
          draft.set(key, value === undefined ? undefined : (JSON.parse(JSON.stringify(value)) as Json));
        },
      };
      try {
        layer.update(store, layer.args);
      } catch {
        continue;
      }
      layer.touched = touched;
      for (const [key, value] of draft) view.set(key, value);
    }
    for (const sub of this.subs.values()) {
      if (!view.has(sub.key)) continue;
      const value = view.get(sub.key);
      if (value === undefined) continue;
      const shown = JSON.stringify(value);
      if (shown === sub.shown) continue;
      sub.shown = shown;
      sub.onResult(value, sub.lastCommit);
    }
  }
}

export type PaginationStatus = "LoadingFirstPage" | "CanLoadMore" | "LoadingMore" | "Exhausted";

export interface PaginatedState<T = Json> {
  results: T[];
  status: PaginationStatus;
}

interface Page {
  cursor: string | null;
  numItems: number;
  unsubscribe: () => void;
  result?: { page: Json[]; isDone: boolean; continueCursor: string };
}

/**
 * Paginated query over a function that receives `paginationOpts: { numItems, cursor }` and returns
 * `{ page, isDone, continueCursor }` (what `.paginate()` returns). Each page is a subscription;
 * if a page's end cursor changes, the following pages are chained again from there, with no
 * duplicates or gaps. `onError` receives the `error` of any live page (the same text as the
 * `onError` of `subscribe`); a page that was already dropped does not report.
 */
export class PaginatedQuery<T = Json> {
  private pages: Page[] = [];
  /** Sizes of the pages still to be requested again after a re-chain. */
  private chain: number[] = [];
  private disposed = false;

  constructor(
    private readonly client: VitralClient,
    private readonly fn: string,
    private readonly args: Args,
    initialNumItems: number,
    private readonly onChange: (state: PaginatedState<T>) => void,
    private readonly onError?: ErrorHandler,
  ) {
    this.addPage(null, initialNumItems);
  }

  loadMore(numItems: number): boolean {
    const last = this.pages[this.pages.length - 1];
    if (this.disposed || !last?.result || last.result.isDone || this.chain.length > 0) return false;
    this.addPage(last.result.continueCursor, numItems);
    this.emit();
    return true;
  }

  dispose(): void {
    this.disposed = true;
    for (const page of this.pages) page.unsubscribe();
    this.pages = [];
  }

  state(): PaginatedState<T> {
    const results: T[] = [];
    let status: PaginationStatus = "Exhausted";
    for (let i = 0; i < this.pages.length; i++) {
      const page = this.pages[i];
      if (!page.result) {
        status = i === 0 ? "LoadingFirstPage" : "LoadingMore";
        break;
      }
      results.push(...(page.result.page as T[]));
      if (i === this.pages.length - 1) status = page.result.isDone ? "Exhausted" : "CanLoadMore";
    }
    if (status === "CanLoadMore" && this.chain.length > 0) status = "LoadingMore";
    return { results, status };
  }

  private addPage(cursor: string | null, numItems: number): void {
    const page: Page = { cursor, numItems, unsubscribe: () => {} };
    this.pages.push(page);
    page.unsubscribe = this.client.subscribe(
      this.fn,
      { ...this.args, paginationOpts: { numItems, cursor } },
      (value) => this.onPage(page, value),
      (message) => {
        if (!this.disposed && this.pages.includes(page)) this.onError?.(message);
      },
    );
    // A synchronous callback (cache) may have dropped this page or disposed everything before the
    // real unsubscribe was available: in that case it is cancelled here so no live subscription remains.
    if (this.disposed || !this.pages.includes(page)) page.unsubscribe();
  }

  private onPage(page: Page, value: Json): void {
    if (this.disposed) return;
    const at = this.pages.indexOf(page);
    if (at < 0) return;
    const v = value as { page?: Json[]; isDone?: boolean; continueCursor?: string };
    if (!v || !Array.isArray(v.page)) return;
    const before = page.result?.continueCursor;
    page.result = { page: v.page, isDone: v.isDone === true, continueCursor: String(v.continueCursor ?? "") };
    const next = this.pages[at + 1];
    if (next && (page.result.isDone || before !== page.result.continueCursor)) {
      // Re-chain: the following pages are requested again from the new cursor, one after another.
      const tail = this.pages.splice(at + 1);
      for (const old of tail) old.unsubscribe();
      this.chain = page.result.isDone ? [] : tail.map((old) => old.numItems).concat(this.chain);
    }
    if (at === this.pages.length - 1 && this.chain.length > 0 && !page.result.isDone) {
      this.addPage(page.result.continueCursor, this.chain.shift() as number);
    } else if (page.result.isDone && at === this.pages.length - 1) {
      this.chain = [];
    }
    this.emit();
  }

  private emit(): void {
    if (!this.disposed) this.onChange(this.state());
  }
}
