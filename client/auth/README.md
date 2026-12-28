# `@vitral-dev/auth`

Client for Vitral native auth (`native` in `auth.config.json`). In the browser it fetches and
refreshes the access token, keeps tabs in sync, and binds to `VitralClient`. On your server,
`@vitral-dev/auth/server` keeps the refresh token in an HttpOnly cookie, out of reach of page
scripts. Licensed under MIT. No dependencies; peers: `@vitral-dev/client` (types only)
and, optionally, React (`@vitral-dev/auth/react`). Build and tarball check: `scripts/sdk/`.

The engine contract it follows is in [docs/operations/auth-client.md](../../docs/operations/auth-client.md).

## Setup

| Your app | Use | Refresh token |
|---|---|---|
| Has a server: Next.js, SvelteKit, Remix, Hono, Express, Bun, … | **[HttpOnly cookie proxy](#apps-with-a-server-httponly-cookie-proxy) (recommended)**: `createVitralAuthServer` + `createVitralProxyAuth` | in an HttpOnly cookie; JavaScript never sees it |
| Static files only, no server | [Direct mode](#static-spas-without-a-server-direct-mode): `createVitralAuth` | in `localStorage`; any script on the page can read it |

If your app has a server, use the proxy: it takes one route. After setup both modes give you the same
client (`signIn`, `signOut`, `attach`, the React hooks).

## Apps with a server (HttpOnly cookie proxy)

The browser calls a route on your own origin, and that route calls the engine. It keeps the refresh
token in an `__Host-` HttpOnly cookie and strips it from every answer. It uses only web-standard
`Request`, `Response` and `Headers`, and it does not import any framework.

### 1. The server route

```ts
// lib/vitral-auth.ts  (server only)
import { createVitralAuthServer } from "@vitral-dev/auth/server";

export const vitralAuth = createVitralAuthServer({
  engineUrl: process.env.VITRAL_URL!,                // the engine's http(s) origin
  audience: "my-app",                                // native.applicationID
  issuer: process.env.VITRAL_AUTH_ISSUER,
  appOrigins: ["https://app.example.com"],           // the only origins that may POST
  basePath: "/api/auth",
  clientIp: (req) => req.headers.get("x-real-ip"),   // platform-specific; see the notes below
});
```

Mount it on every path under `basePath`. It takes the `Request` and returns the `Response`:

```ts
// Next.js: app/api/auth/[...path]/route.ts
import { vitralAuth } from "@/lib/vitral-auth";
export const { GET, POST } = vitralAuth;
export const dynamic = "force-dynamic";
```

```ts
// SvelteKit: src/routes/api/auth/[...path]/+server.ts
export const GET = ({ request }) => vitralAuth.GET(request);
export const POST = ({ request }) => vitralAuth.POST(request);

// Remix / React Router: app/routes/api.auth.$.ts
export const loader = ({ request }) => vitralAuth.GET(request);
export const action = ({ request }) => vitralAuth.POST(request);

// Hono
app.get("/api/auth/*", (c) => vitralAuth.GET(c.req.raw));
app.post("/api/auth/*", (c) => vitralAuth.POST(c.req.raw));

// Bun
Bun.serve({ routes: { "/api/auth/*": { GET: vitralAuth.GET, POST: vitralAuth.POST } } });

// Express 5: `getRequestListener` (@hono/node-server) turns Node's request into a `Request`.
// Mount it before `express.json()`, which would consume the body.
app.get("/api/auth/*path", getRequestListener((req) => vitralAuth.GET(req)));
app.post("/api/auth/*path", getRequestListener((req) => vitralAuth.POST(req)));
```

### 2. The browser client

```ts
import { VitralClient } from "@vitral-dev/client";
import { createVitralProxyAuth } from "@vitral-dev/auth";

const url = "wss://api.example.com";                                // the engine, for the WebSocket
const auth = createVitralProxyAuth({ url, basePath: "/api/auth" }); // the same basePath as the server
const client = new VitralClient(url);
const detach = auth.attach(client); // client.setAuth(...) + re-auth when the session changes
```

The WebSocket still goes straight to the engine, with the short-lived access token (300 s), which is
kept in memory. So the engine's `allowedOrigins` must list the app's origin.

The browser client is browser-only. With server rendering, create it lazily instead of at module
scope of a `"use client"` file: without `window` it never restores, and its origin (from `location`)
is read only on the first request. In Next.js:

```tsx
// app/providers.tsx
"use client";
import { useState, type ReactNode } from "react";
import { VitralClient } from "@vitral-dev/client";
import { createVitralProxyAuth } from "@vitral-dev/auth";
import { VitralAuthProvider } from "@vitral-dev/auth/react";

const url = process.env.NEXT_PUBLIC_VITRAL_WS!;
const create = () => ({
  auth: createVitralProxyAuth({ url, basePath: "/api/auth" }),
  client: new VitralClient(url),
});
let browser: ReturnType<typeof create> | undefined;
// One pair per browser tab. Next also renders this module on the server: there the auth client is
// inert (it stays `loading` and sends nothing) and the VitralClient opens no socket.
const getClients = () => (typeof window === "undefined" ? create() : (browser ??= create()));

export function Providers({ children }: { children: ReactNode }) {
  const [{ auth, client }] = useState(getClients);
  return <VitralAuthProvider auth={auth} client={client}>{children}</VitralAuthProvider>;
}
```

### 3. The session on the server

```ts
// Next.js: Server Component, route handler or middleware
const s = await vitralAuth.getSessionStatus(await cookies());   // or (request) / (request.cookies)
```

In any other framework pass the `Request` (`event.request` in SvelteKit, `c.req.raw` in Hono), not the
framework's cookie object: a cookie object works only if its `get(name)` returns `{ value }`, as Next's does.

### Notes

- `basePath` is the path as it appears in `request.url`, so it includes any Next `basePath`
  (`/docs/api/auth` with `basePath: "/docs"`). Any path works if the browser and the server use the
  same value. The engine's route goes after it: `/api/auth/auth/password/sign-in`.
- `getSessionStatus()` returns `signedIn` (with `session`), `stale` or `signedOut`. It verifies the
  access cookie locally (ES256 against the engine JWKS) and never refreshes. `getSession()` returns
  the session or `null`; `requireSession()` throws `VitralSessionRequired` (`status: 401`).
  `{ live: true }` also asks the engine whether the session is still open (one round trip).
- `stale` means a refresh cookie is there but the access cookie is missing or does not verify (more
  than 5 minutes idle, for example). Render a "restoring" shell. The browser client restores the
  session, and the page re-renders only when the identity differs from what SSR rendered:

  ```tsx
  "use client";
  import { useEffect, useRef, type ReactNode } from "react";
  import { useRouter } from "next/navigation";
  import { useAuth } from "@vitral-dev/auth/react";

  // serverKey: what SSR rendered — the sessionId when `signedIn`, "signedOut", or null when `stale`.
  export function RestoreGate({ serverKey, children }: { serverKey: string | null; children: ReactNode }) {
    const state = useAuth();
    const router = useRouter();
    const key = state.status === "loading" ? null : state.status === "signedIn" ? state.sessionId : "signedOut";
    const rendered = useRef(serverKey);
    useEffect(() => {
      if (key === null || key === rendered.current) return; // still loading, or nothing changed
      rendered.current = key;
      router.refresh();
    }, [key, router]);
    return key === null && serverKey === null ? <p>Restoring your session…</p> : <>{children}</>;
  }

  // In a Server Component:
  // const s = await vitralAuth.getSessionStatus(await cookies());
  // const serverKey = s.status === "signedIn" ? s.session.sessionId : s.status === "signedOut" ? "signedOut" : null;
  ```
- `clientIp` is required. The engine rate-limits by IP, and behind the proxy every user would
  otherwise share your server's bucket. See
  [docs/operations/auth-client.md](../../docs/operations/auth-client.md#proxy-mode) for the topology
  and the engine variables. `"none"` is an explicit opt-out. `clientIp` must read a header that your
  hosting platform sets and overwrites on every request (the `x-real-ip` above is only an example);
  a header the browser can send through unchanged lets anyone pick their rate-limit bucket.
- `engineUrl` is an origin only (`https://host[:port]`); a path, query or credentials throw.
- With several `appOrigins`, each origin must serve the route itself: the browser has to call it
  same-origin (`Sec-Fetch-Site: same-origin`), so one origin cannot post to another's proxy.
- On `http://localhost`, Chrome and Firefox accept the default `Secure` cookies. Safari does not:
  pass `secure: false` in development (only allowed with localhost origins; the cookies then drop
  the `__Host-` prefix).
- Do not log the `Cookie` header in your app. The refresh cookie is on `Path=/`.

## Static SPAs without a server (direct mode)

For an app that is only static files, with no server that could hold a cookie. The browser calls the
engine directly:

```ts
import { VitralClient } from "@vitral-dev/client";
import { createVitralAuth } from "@vitral-dev/auth";

const auth = createVitralAuth({ url: "wss://api.example.com" });
const client = new VitralClient("wss://api.example.com");
const detach = auth.attach(client);
```

> **XSS warning.** In this mode the refresh token is in `localStorage`, so any script that runs
> on your origin (an XSS, a compromised dependency) can read it and keep the session alive for up to
> 30 days. Use a strict CSP and keep third-party scripts off the origin. If the app has a server, or
> gets one, use the [HttpOnly cookie proxy](#apps-with-a-server-httponly-cookie-proxy): the refresh
> token never reaches JS. An XSS there can still use the 300 s access token while it runs, but it
> cannot take the session away. The engine uses the same 30-day inactivity for every client; a
> shorter SPA timeout is an engine follow-up.

To move an app from direct mode to the proxy, add the route and replace `createVitralAuth({ url })` with
`createVitralProxyAuth({ url, basePath })`. Users sign in once more, because the proxy does not read the
`localStorage` record. Delete the old record too: call `signOut()` in the direct client, or remove its key
(see [Storage](#storage)).

## Using the client

The same in both modes:

```ts
const r = await auth.signIn.password({ email, password });
if (r.status === "mfaRequired") await auth.mfa.verify({ ...r.challenge, code });
await auth.signOut();
```

`auth.attach(client)` calls `client.setAuth(auth.tokenFetcher())`. It calls `setAuth` again only
when the identity changes (signed out, or another `sessionId`), not on token rotation. When the
WebSocket reports `NOT_LOGGED_IN` or `invalid token` (`VitralClient.onAuthError`), it checks the
session once (many subscriptions erroring at the same time give one check); a revoked session
signs out every tab. The function it returns detaches and calls `client.setAuth(null)`.
Without `attach`: `client.setAuth(vitralAuthTokenFetcher(auth))`.

`AuthState` is `loading`, `signedOut`, or `signedIn` with `userId` (`sub`), `sessionId` (`sid`),
`issuer`, `expiresAt` (local ms), and `amr`/`authTime` when the token has them. These are read from
the access token **without verifying it**. They are UI hints. Authorization stays on the server.

Wrapped routes: password sign-up, verify, sign-in, recovery start and complete, password change,
MFA verify (login mode), sign-out, list and revoke sessions (one, or all the others), magic link and email OTP
(`auth.email.start` / `complete`), OAuth (`auth.oauth.start` / `callback`), the account summary, and the TOTP
and passkey management of a signed-in user (see [Account and security](#account-and-security)). Signing in
with a passkey, without a password, is not wrapped. It goes through the seam:

```ts
const { id, publicKey } = await auth.request("POST", "/auth/passkey/authenticate/start", {});
const body = await auth.request("POST", "/auth/passkey/authenticate/complete", { id, credential });
await auth.acceptSignInResponse(body); // tokens → signed in; { mfaRequired } → the challenge
```

If the engine has [bot protection](../../docs/operations/auth-area.md#bot-protection) on, sign-up and
recovery start need the challenge's token. It works once, so reset the widget after each call:

```ts
await auth.signUp.password({ email, password, botToken });
await auth.recovery.start({ email, botToken });
```

The session list and its two actions work the same in proxy and direct mode:

```ts
for (const s of await auth.listSessions()) {
  // s.device is a summary such as "Chrome on macOS", or "Unknown". s.lastSeenAt can be 5 minutes behind.
  console.log(s.device, s.lastSeenAt, s.current ? "(this one)" : "");
}
await auth.revokeSession(sessionId);
const { revoked } = await auth.revokeOtherSessions(); // this session stays; the others sign out
```

The engine can also email the user about a sign-in from a new device: see
[security notices](../../docs/operations/auth-area.md#security-notices).

### Account and security

The same in proxy and direct mode. Every call needs a signed-in user:

```ts
const account = await auth.getAccount();
// { userId, email, emailVerified, hasPassword, totpEnabled, passkeyCount, providers }

const { secret, otpauthUri } = await auth.totp.enroll();       // show it once, as text or as a QR code
const { backupCodes } = await auth.totp.completeEnrollment({ code });
await auth.totp.regenerateBackupCodes({ code });               // the old codes stop working
await auth.totp.remove({ code });                              // or { backupCode }

const { id, publicKey } = await auth.passkeys.registerStart();
await auth.passkeys.registerComplete({ id, credential, name: "Laptop" });
await auth.passkeys.list();                                    // and rename({ id, name }), remove({ id })
```

`publicKey` is the engine's JSON, with its binary fields in base64url, and `credential` goes back in the
same form. The client does not call `navigator.credentials`: `@vitral-dev/auth-ui` does, or use
`PublicKeyCredential.parseCreationOptionsFromJSON` and `credential.toJSON()` where the browser has them.

`totp.enroll`, `totp.completeEnrollment`, `passkeys.registerStart`, `passkeys.registerComplete` and
`passkeys.remove` need a sign-in from the last 10 minutes. Otherwise they throw `reauth_required`. A user
who has a factor can step up instead of signing in again. Then repeat the call:

```ts
await auth.totp.stepUp({ code });                              // or { backupCode }

const step = await auth.passkeys.stepUpStart();
await auth.passkeys.stepUpComplete({ id: step.id, credential });
```

A step-up answers with a new access token for the session that is already open. The client replaces its
access token, keeps the refresh token (or the cookie), and updates `amr` and `authTime`, so the next call
uses it. The next refresh drops both, so step up right before the call that needs it. A token of
another user or another session is rejected with `session_inactive` and changes nothing.
`auth.acceptStepUpResponse(body)` does the same for an answer you requested yourself.

Sign-up, recovery and email sign-in return `{ id, browserSecret }`; OAuth start returns `{ state,
nonce, codeVerifier }` with the URL. The callback of Claude also needs `iss`, from the redirect
([Sign in with Claude](../../docs/operations/sign-in-with-claude.md)). The package does not persist them: keep them in the app (never
in a URL). `@vitral-dev/auth-ui` (`ui/auth-ui/`) does that for its forms.

## React

```tsx
import { VitralAuthProvider, useAuth, useAuthActions } from "@vitral-dev/auth/react";

<VitralAuthProvider auth={auth} client={client}>…</VitralAuthProvider>

const state = useAuth();             // AuthState
const { signIn, signOut } = useAuthActions();
```

`useAuthClient()` returns the instance. The provider runs `auth.attach(client)` in an effect when
`client` is given. The name `useVitralAuth` is not reused: `@vitral-dev/client/react` already exports it
for the WebSocket state, and it keeps working.

## Storage

In proxy mode the browser stores no token: the record is in memory (`refreshToken: null`), and only the
cross-tab lease can use `localStorage`. The rest of this section is about direct mode.

The record lives under `vitral-auth:v1:<origin>` (option `namespace`). Default storage is
`localStorage` when it can be written, otherwise memory. `storage: "memory"` keeps it in this
instance only (lost on reload, and other tabs cannot adopt it). A record that does not parse is
deleted; a record with a newer `v` is left alone and the tab is signed out.

## Cross-tab guarantees

- At most one refresh in flight per deployment across the tabs of a browser profile: Web Locks
  (`navigator.locks`), else a lease in `localStorage`, else an in-process lock. Inside the lock the
  tab re-reads storage and adopts a token another tab already rotated, and it writes the new tokens
  before it releases the lock. A refresh token is never presented twice by design.
- A forced refresh never returns the same access token twice to the same tab.
- Sign-out always succeeds locally, under the same lock, and reaches every tab through
  `BroadcastChannel` and the `storage` event (either one is enough). Sync messages never carry
  tokens.
- Network errors and 5xx are retried inside the lock at +300 ms and +1 s, but only while the retry
  leaves at most 4 s after the first attempt, so it lands inside the engine's 5 s grace and a lost
  response gets the same successor. The refresh request times out after 3 s, so after a timeout
  there is one retry (at about 3.3 s) and no second one. Then backoff (2 s doubling to 60 s, and at
  once on `online`). The tab stays signed in. If the engine did rotate a request whose response
  never arrived and no retry got through within the grace, the next attempt is reuse and the
  session ends. `NOT_LOGGED_IN`, `session inactive` and `invalid refresh` sign out (after checking
  storage for a newer token).
- If a tab is disposed while its refresh is in flight, a successful answer is still written to
  storage and announced to the other tabs.

Limits: the storage lease is best-effort across real processes (it is only used without Web Locks).
A waiting tab takes it only when its `until` has passed (the holder renews it while it lives), or,
when storage cannot hold the lease at all, after 15 s of waiting. The engine's 5 s grace is per
process, so one replica is the supported deployment. If `localStorage` cannot be written (quota),
the tab that got new tokens keeps them in memory and keeps using them, and never presents the
redeemed refresh token again. The other tabs still read the old record: one that refreshes with it
after the 5 s grace is reuse, and the engine revokes the session in every tab. A write that later
succeeds, or any change another tab makes to the record, replaces the memory copy.

## Errors

Failures are `VitralAuthError` with `code`, `status`, `retryAfterSeconds` (429) and `serverMessage`
(the scene's own text for `rejected`). Messages never include passwords, tokens, codes or
`browserSecret`. `ENGINE_ERRORS` maps the engine strings:

| Code | Engine string |
|---|---|
| `invalid_credentials` | `incorrect email or password` |
| `invalid_password` | `incorrect password` |
| `invalid_code` | `invalid code` |
| `invalid_email` | `invalid email` |
| `password_too_short` / `password_too_long` | `password too short` / `password too long` |
| `rate_limited` | `too many attempts` (`Retry-After`) |
| `email_taken` | `this email is already registered` |
| `password_save_failed` | `could not store the password` |
| `too_many_sessions` / `too_many_refresh` | `too many sessions` / `too many outstanding refresh tokens` |
| `invalid_refresh` / `session_inactive` / `not_logged_in` | `invalid refresh` / `session inactive` / `NOT_LOGGED_IN` |
| `invalid_token` / `missing_token` | `invalid token` / `token is required` |
| `session_not_found` | `session not found` |
| `origin_not_allowed` | `origin not allowed` |
| `native_off` / `method_unavailable` | `native auth is off` / `method unavailable` |
| `misconfigured` | `createUser is required`, `sendEmail is required`, `… must be an internal…`, `sendEmail does not accept the arguments` |
| `factor_active` / `too_many_passkeys` | `a factor is already active` / `too many passkeys` |
| `reauth_required` | `reauthentication required` |
| `bot_check_required` / `bot_check_failed` / `bot_check_unavailable` | `bot check required` / `bot check failed` / `bot check unavailable` |
| `bad_request` | `invalid json`, `the body exceeds the limit` |
| `internal` | `internal error`, any 5xx, an unreadable success body |
| `network` / `timeout` | no response / 6 s timeout (3 s for `/auth/token/refresh`) |
| `rejected` | any other text (kept in `serverMessage`) |

## Seams

- `AuthTransport` (`refreshTokenInJs`). `directTransport` talks to the engine. `proxyTransport`
  (used by `createVitralProxyAuth`, see [the proxy](#apps-with-a-server-httponly-cookie-proxy)) sets
  `refreshTokenInJs: false`: refresh is sent as `{ reuse: true }` (initial, adopt, normal,
  proactive) or `{}` (forced, check, sign-out), the record stores `refreshToken: null`, a token
  answer's `expiresIn` sets the local expiry, and a first load without a record tries one refresh
  (the cookie may exist) and retries with backoff after a transient failure. `signOut()` with no
  bearer still posts `/auth/sign-out` so the proxy can clear the cookie. Locks and sync are
  unchanged.
- `request()` for the routes not wrapped here (signing in with a passkey), with `acceptSignInResponse()` for an
  answer that signs in and `acceptStepUpResponse()` for one that renews the proof of the open session.
- Every browser global (`navigator.locks`, `localStorage`, `BroadcastChannel`, `fetch`, timers,
  `Date.now`) is read once in the defaults and can be injected (`storage`, `locks`, `lock`, `sync`,
  `fetch`, `transport`, `env`).

## Tests

`cd client && bun test` runs them (`client/auth/**/*.test.ts`, including `server/`).
`integration.test.ts`, `proxy.integration.test.ts` and `bot.integration.test.ts` start the real server the way
`client/vitral.test.ts` does (Postgres from `VITRAL_TEST_PG`, `psql`, and `cargo run --bin vitral`,
in `test/server.ts`) with the scenes in `test/scenes/`.
