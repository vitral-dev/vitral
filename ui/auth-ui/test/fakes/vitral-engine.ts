// A deterministic fake of the engine routes C3 calls: sign-up + verify, sign-in, recovery,
// magic link / email OTP, TOTP verify, OAuth start + callback, sign-out, refresh. Bodies and
// error texts follow `src/auth_*.rs`. Not a test file.
import { unsignedJwt } from "../../../../client/auth/test/fakes";

/** What the redirect of Claude carries in `iss`. */
export const CLAUDE_ISSUER = "https://identity.anthropic.com/users";
export const FAKE_TOTP = "123456";
export const FAKE_BACKUP_CODES = ["ABCDEFGH23", "JKLMNPQR45"];

type User = { id: string; email: string; password: string; mfa: boolean; disabled: boolean; usedBackup: Set<string> };
type Challenge = { kind: "verify_email" | "recovery" | "magic" | "otp"; email: string; code: string | null; secret: string; password?: string; consumed: boolean };
export type Injected = { status: number; error: string; retryAfter?: number };

function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });
}

export interface FakeVitralEngineOptions {
  /** Strip `/api/vitral-auth` and drop `refreshToken` from responses, like the auth proxy. */
  proxyBasePath?: string;
  issuer?: string;
}

export function fakeVitralEngine(o: FakeVitralEngineOptions = {}) {
  const users = new Map<string, User>();
  const challenges = new Map<string, Challenge>();
  const mfa = new Map<string, { userId: string; token: string; first: string }>();
  const oauth = new Map<string, { provider: string; nonce: string; verifier: string }>();
  const outbox: { email: string; kind: Challenge["kind"]; id: string; code: string }[] = [];
  const injected: Injected[] = [];
  const requests: string[] = [];
  const bodies: { path: string; body: unknown }[] = [];
  let seq = 0;

  const next = (prefix: string) => `${prefix}${++seq}`;

  function tokens(user: User, extra: Record<string, unknown> = {}) {
    const sid = next("s");
    const iat = Math.floor(Date.now() / 1000);
    const accessToken = unsignedJwt({ iss: o.issuer ?? "vitral-fake", aud: "fake", sub: user.id, sid, iat, exp: iat + 300, ...extra });
    return o.proxyBasePath ? { accessToken, expiresIn: 300 } : { accessToken, refreshToken: next("rt_") };
  }

  function firstFactor(user: User, method: string): Response {
    if (user.disabled) return json(401, { error: "NOT_LOGGED_IN" });
    if (user.mfa) {
      const id = next("mfa");
      const token = `mfa_tok_${seq}`;
      mfa.set(id, { userId: user.id, token, first: method });
      return json(200, { mfaRequired: true, id, mfaToken: token });
    }
    return json(200, tokens(user, { amr: [method] }));
  }

  function newChallenge(kind: Challenge["kind"], email: string, withCode: boolean, password?: string) {
    const id = next("ch");
    const secret = `bs_${seq}`;
    const code = withCode ? String(10_000_000 + seq * 7919).slice(0, 8) : null;
    challenges.set(id, { kind, email, code, secret, password, consumed: false });
    if (code) outbox.push({ email, kind, id, code });
    return { message: "check your email", id, browserSecret: secret };
  }

  function takeChallenge(kind: Challenge["kind"], body: Record<string, unknown> | null): Challenge | Response {
    const id = String(body?.id ?? "");
    const code = String(body?.code ?? "");
    if (!/^\d{8}$/.test(code)) return json(400, { error: "invalid code" });
    const ch = challenges.get(id);
    if (!ch || ch.consumed || ch.kind !== kind || ch.secret !== body?.browserSecret || ch.code !== code) {
      return json(400, { error: "invalid code" });
    }
    ch.consumed = true;
    return ch;
  }

  function userByEmail(email: string): User | undefined {
    return [...users.values()].find((u) => u.email === email);
  }

  async function handle(req: Request): Promise<Response> {
    const url = new URL(req.url);
    let path = url.pathname;
    if (o.proxyBasePath) {
      if (!path.startsWith(`${o.proxyBasePath}/`)) return json(404, { error: "does not exist" });
      path = path.slice(o.proxyBasePath.length);
    }
    requests.push(`${req.method} ${path}`);
    const body = req.method === "POST" ? ((await req.json().catch(() => null)) as Record<string, unknown> | null) : null;
    bodies.push({ path, body });
    if (path === "/auth/token/refresh") return json(401, { error: "invalid refresh" });
    const fault = injected.shift();
    if (fault) {
      const headers: Record<string, string> = fault.retryAfter !== undefined ? { "retry-after": String(fault.retryAfter) } : {};
      return json(fault.status, { error: fault.error }, headers);
    }
    const email = typeof body?.email === "string" ? body.email.trim().toLowerCase() : "";
    switch (path) {
      case "/auth/password/sign-up": {
        if (!email.includes("@")) return json(400, { error: "invalid email" });
        const password = String(body?.password ?? "");
        if (password.length < 10) return json(400, { error: "password too short" });
        // The same answer for an address that is already verified (no code is sent).
        return json(200, newChallenge("verify_email", email, !userByEmail(email), password));
      }
      case "/auth/password/verify": {
        const ch = takeChallenge("verify_email", body);
        if (ch instanceof Response) return ch;
        const user: User = { id: next("u"), email: ch.email, password: ch.password ?? "", mfa: false, disabled: false, usedBackup: new Set() };
        users.set(user.id, user);
        return json(200, tokens(user, { amr: ["pwd"] }));
      }
      case "/auth/password/sign-in": {
        const user = userByEmail(email);
        if (!user || user.password !== body?.password) return json(401, { error: "incorrect email or password" });
        return firstFactor(user, "pwd");
      }
      case "/auth/password/recovery": {
        if (!email.includes("@")) return json(400, { error: "invalid email" });
        return json(200, newChallenge("recovery", email, !!userByEmail(email)));
      }
      case "/auth/password/recovery/complete": {
        const newPassword = String(body?.newPassword ?? "");
        if (newPassword.length < 10) return json(400, { error: "password too short" });
        const ch = takeChallenge("recovery", body);
        if (ch instanceof Response) return ch;
        const user = userByEmail(ch.email);
        if (user) user.password = newPassword;
        return json(200, { ok: true });
      }
      case "/auth/email/magic":
      case "/auth/email/otp": {
        if (!email.includes("@")) return json(400, { error: "invalid email" });
        const kind = path.endsWith("magic") ? "magic" : "otp";
        return json(200, newChallenge(kind, email, !!userByEmail(email)));
      }
      case "/auth/email/magic/complete":
      case "/auth/email/otp/complete": {
        const kind = path.includes("magic") ? "magic" : "otp";
        const ch = takeChallenge(kind, body);
        if (ch instanceof Response) return ch;
        const user = userByEmail(ch.email);
        if (!user) return json(400, { error: "invalid code" });
        return firstFactor(user, kind);
      }
      case "/auth/totp/verify": {
        const row = mfa.get(String(body?.id ?? ""));
        if (!row || row.token !== body?.mfaToken) return json(400, { error: "invalid code" });
        const user = users.get(row.userId)!;
        if (typeof body?.code === "string") {
          if (body.code !== FAKE_TOTP) return json(400, { error: "invalid code" });
        } else if (typeof body?.backupCode === "string") {
          if (!FAKE_BACKUP_CODES.includes(body.backupCode) || user.usedBackup.has(body.backupCode)) return json(400, { error: "invalid code" });
          user.usedBackup.add(body.backupCode);
        } else {
          return json(400, { error: "invalid json" });
        }
        mfa.delete(String(body?.id));
        return json(200, tokens(user, { amr: [row.first, "totp"], auth_time: Math.floor(Date.now() / 1000) }));
      }
      case "/auth/oauth/google/start":
      case "/auth/oauth/github/start":
      case "/auth/oauth/claude/start": {
        const provider = path.split("/")[3];
        const state = next("state_");
        const nonce = next("nonce_");
        const verifier = next("verifier_");
        oauth.set(state, { provider, nonce, verifier });
        return json(200, { authorizationUrl: `https://${provider}.example/authorize?state=${state}`, state, nonce, codeVerifier: verifier });
      }
      case "/auth/oauth/google/callback":
      case "/auth/oauth/github/callback":
      case "/auth/oauth/claude/callback": {
        const provider = path.split("/")[3];
        const row = oauth.get(String(body?.state ?? ""));
        if (!row || row.provider !== provider) return json(400, { error: "invalid state" });
        oauth.delete(String(body?.state));
        if (row.verifier !== body?.codeVerifier) return json(400, { error: "invalid pkce" });
        if (row.nonce !== body?.nonce) return json(400, { error: "invalid nonce" });
        if (provider === "claude" && body?.iss !== CLAUDE_ISSUER) return json(400, { error: "invalid issuer" });
        const providerEmail = `${String(body?.code ?? "")}@${provider}.example`;
        let user = userByEmail(providerEmail);
        if (!user) {
          user = { id: next("u"), email: providerEmail, password: "", mfa: false, disabled: false, usedBackup: new Set() };
          users.set(user.id, user);
        }
        return firstFactor(user, provider);
      }
      case "/auth/sign-out":
        return json(200, { ok: true });
      default:
        return json(404, { error: "does not exist" });
    }
  }

  const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => handle(new Request(input, init))) as typeof fetch;

  return {
    fetch: fetchImpl,
    requests,
    bodies,
    outbox,
    seedUser(u: { email: string; password: string; mfa?: boolean; disabled?: boolean }) {
      const user: User = { id: next("u"), email: u.email.toLowerCase(), password: u.password, mfa: !!u.mfa, disabled: !!u.disabled, usedBackup: new Set() };
      users.set(user.id, user);
      return user.id;
    },
    /** The last code mailed to that address, or null (unknown address: nothing was sent). */
    lastCode(email: string, kind?: Challenge["kind"]): { id: string; code: string } | null {
      const found = outbox.filter((m) => m.email === email.toLowerCase() && (!kind || m.kind === kind)).at(-1);
      return found ? { id: found.id, code: found.code } : null;
    },
    inject(fault: Injected) {
      injected.push(fault);
    },
  };
}

export type FakeVitralEngine = ReturnType<typeof fakeVitralEngine>;
