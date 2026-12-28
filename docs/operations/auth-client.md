# Auth client contract (`@vitral-dev/auth`)

`client/auth/` is the client for native auth: a browser client, and a route handler for apps with a
server. This page is what it expects from the engine and how it uses the routes. The engine side is
[auth-area.md](auth-area.md). Setup, with code for each framework, is in
[client/auth/README.md](../../client/auth/README.md).

## Which mode to use

| | Proxy mode (recommended) | Direct mode |
|---|---|---|
| For | any app with a server: Next.js, SvelteKit, Remix, Hono, Express, Bun, … | static SPAs without a server |
| Browser client | `createVitralProxyAuth({ url, basePath })` | `createVitralAuth({ url })` |
| Server | `createVitralAuthServer` from `@vitral-dev/auth/server`, on a route of the app | none |
| Refresh token | HttpOnly cookie, never in JS | `localStorage`, readable by any script on the origin |
| An XSS can | use the 300 s access token while it runs | take the refresh token and keep the session for up to 30 days |

Use proxy mode if the app has a server. Direct mode is the fallback for an app that is only static
files. The access token, the WebSocket and the client's methods are the same in both.

## Proxy mode

The recommended setup for any app with a server. `@vitral-dev/auth/server` (`client/auth/server/`) is
a route handler for Next.js App Router, or anything with web-standard `Request`/`Response`. The browser uses
`createVitralProxyAuth({ url, basePath })`, which sends every `/auth/*` call to
`{origin}{basePath}/auth/...` with `credentials: "same-origin"`. The proxy calls the engine server to
server. The refresh token lives only in an httpOnly cookie and never reaches JS. The access token is
still returned as JSON and kept in memory: the WebSocket and the bearer routes need it, and it lives
300 s.

The browser client is browser-only: create it in the browser (lazily in a provider, see the README).
Created where there is no `window` (the SSR of a `"use client"` module), it does not throw, sends
nothing and stays `loading`; its origin comes from `location` on the first request, not at
construction. `engineUrl` is an origin only: a path, query or credentials make construction throw.

### Cookies

Both are set only by the proxy, always `HttpOnly; Secure; SameSite=Lax; Path=/`, with no `Domain`.

| Name | Value | Max-Age |
|---|---|---|
| `__Host-vitral-refresh` | `v1.<sid>.<refreshToken>` (both base64url-safe) | 2 592 000 (30 days), rewritten on every rotation |
| `__Host-vitral-access` | the access JWT | `exp − now` (≤ 300). Not set over 3800 bytes; SSR then reports `stale` |

Clearing sets the same attributes with an empty value and `Max-Age=0`. With `secure: false` the names
are `vitral-refresh` and `vitral-access` and `Secure` is omitted; construction throws unless every
app origin is `http://localhost`, `http://127.0.0.1` or `http://[::1]` (any port). Chrome and Firefox
accept `Secure` on `http://localhost`, so the default works there; Safari needs `secure: false`. The
cookie can outlive the session's 30-day absolute expiry: the engine then answers a terminal 401 and
the proxy clears it.

### Routes

The proxy forwards an explicit list (`PROXY_ROUTES` in `server/routes.ts`), not every `/auth/*`.
`server/routes.test.ts` compares it with `src/server.rs`, so a new engine route fails CI until it is
added or excluded.

| Kind | Routes |
|---|---|
| `refresh` | `POST /auth/token/refresh` |
| `signout` | `POST /auth/sign-out` |
| `plain` | `GET /auth/account`, `GET /auth/sessions`; `POST` `/auth/sessions/revoke`, `/auth/sessions/revoke-others`, `/auth/password/*` (6), `/auth/oauth/{google,github,claude}/{start,callback}`, `/auth/email/{magic,otp}[/complete]`, `/auth/totp/*` (5), `/auth/passkey/*` (7) |
| not forwarded | `GET /auth/.well-known/jwks.json` (`getSession` reads it from the engine), the `GET`s of the email routes |

An unknown path, `//`, `.`/`..` segments, or an encoded `/` or `\` is 404 `route not found`. A
known path with another method, including `OPTIONS` and `HEAD`, is 405 `method not allowed`. The
query string is never forwarded. No answer carries CORS headers.

### Request checks

Every `POST`, before the body is read:

- `Origin` must be present and exactly one of the normalized `appOrigins`. Missing, `null`, another
  scheme, host or port: 403 `origin not allowed`. Every current browser sends `Origin` on a
  non-GET request, same-origin included.
- `Sec-Fetch-Site`, when present, must be `same-origin` (`same-site`, `cross-site` and `none` are
  403 with the same text). So with several `appOrigins`, each origin must serve the route itself:
  a page on one origin cannot post to the proxy on another.
- The media type must be `application/json` (parameters allowed); otherwise 415 `invalid json`.
- Over 16 384 bytes (by `content-length`, or while reading the stream) is 413
  `the body exceeds the limit`. A body that is not a JSON object is 400 `invalid json`.

`GET /auth/account` and `GET /auth/sessions` need `Authorization: Bearer <jwt>` (otherwise 401 `token is required`) and follow the
same `Origin` and `Sec-Fetch-Site` rules when those headers are present. A cross-site page cannot add
a bearer without a preflight, and the proxy never answers one.

The upstream request is built from scratch: `accept`, `content-type` on `POST`, `authorization` only
when it is a well-formed bearer, the client IP header, and `user-agent`. The browser's `Cookie`,
`Origin`, `Referer`, `X-Forwarded-*` and every other header are not forwarded.

The browser's `User-Agent` goes to the engine so a session gets the device of the browser and not
of the Next server. Only printable ASCII is kept, and at most 512 characters. Without one, the
engine sees the default value of the server's `fetch`, and the summary is `Unknown`. The engine stores a summary such as
`Chrome on macOS`, never the header
([auth area](auth-area.md#device-and-last-use)).

Fetch uses
`redirect: "manual"` (a 3xx is an error) and `cache: "no-store"`. Timeouts: 8 s, and 2500 ms for the
refresh, so the proxy answers 502 before the browser's 3 s timeout.

### Answers

At most 64 KiB is read. A non-JSON answer, a network error or a timeout is 502 `internal error`.
Otherwise the status is copied, plus a numeric `Retry-After`. Every answer has
`content-type: application/json; charset=utf-8`, `cache-control: no-store` and
`x-content-type-options: nosniff`. On a 2xx object:

- `refreshToken` is always deleted.
- With `accessToken` and a cookie-safe `refreshToken` (`[A-Za-z0-9_-]{1,512}`): both cookies are set
  and `expiresIn` (seconds left, server clock) is added. If the request carried the refresh cookie of
  another session whose access cookie still has more than 10 s left, that session gets a best-effort
  engine `/auth/sign-out` (2 s cap), so abandoned sessions do not fill the cap of 100.
- A refresh token that is not cookie-safe: 502 and no cookie.
- With `accessToken` only (TOTP or passkey step-up): the access cookie is replaced only when its
  `sid` equals the refresh cookie's; `expiresIn` is added.
- `{ mfaRequired, id, mfaToken }` passes through untouched.

The proxy never logs bodies, cookies or tokens. Its only log is one fixed `console.warn` per process
when `clientIp` is `"none"` and the engine answers 429.

### Refresh, reuse and sign-out

Only `POST {basePath}/auth/token/refresh` rotates (plus the sign-out fallback, which ends the session
anyway). `getSession()`, middleware and Server Components only read the access cookie.

- Refresh ignores any `refreshToken` from the client and sends the cookie's upstream. No refresh
  cookie: 401 `NOT_LOGGED_IN` and no `Set-Cookie` (an anonymous page load costs no engine call). A
  malformed cookie: the same, and both cookies are cleared.
- `{ reuse: true }` returns `{ accessToken, expiresIn }` from the access cookie with no engine call
  when it decodes, its `sid` is the refresh cookie's, and more than half its life is left. The
  browser sends it for the `initial`, `adopt`, `normal` and `proactive` modes, and `{}` for `forced`,
  `check` and sign-out, so a revocation is still detected through the engine. A reload, a new tab or
  a tab adopting another tab's sign-in costs no rotation.
- Any engine 401 clears both cookies and passes the body through (`NOT_LOGGED_IN`, `session inactive`,
  `invalid refresh`: the browser signs out). 409, 429, 5xx and a network error keep the cookies.
- Sign-out picks a bearer: the `Authorization` header, else the access cookie when it has more than
  10 s left and belongs to the refresh cookie's session, else one refresh with the cookie. It calls
  the engine's `/auth/sign-out` and clears both cookies, except when `Authorization` names another
  session than the cookie (the browser closing its previous session after a new sign-in). An
  upstream failure still clears and answers 502 (`serverRevoked: false`). No cookie and no bearer:
  200 `{ "ok": true }`. The browser posts this route with no bearer when it has no record, so a
  cookie left by a failed page load is cleared too.
- `sessions/revoke` of the cookie's own session clears both cookies after a 200. Other bearer-route
  401s do not clear: the browser then checks the session through the refresh route.

### Races

- Browser refreshes are serialized across tabs by the auth-client lock (Web Locks, else a lease in
  `localStorage` that holds no secret). The cookie jar is shared and updated when the response
  headers arrive, before `fetch` resolves, so the next lock holder presents the successor.
- A lost response works as in direct mode: the browser retries at +300 ms and +1 s within 4 s,
  inside the engine's 5 s grace, and gets the same successor.
- Requests with the same cookie that do race (no lock) land milliseconds apart, so the grace covers
  them on one engine process.
- With two engine processes a grace miss is `invalid refresh`: the proxy clears the cookie and the
  user is signed out (not revoked). One replica is the supported deployment.
- SSR never refreshes. Next fires prefetches in parallel and aborts them on navigation: if an
  aborted response landed after the engine rotated, the browser would keep the old refresh token, and
  the next request after the grace would be reuse and revoke a healthy session. Server Components
  cannot set cookies anyway.

### SSR

`getSessionStatus(cookies, { live })`:

- no refresh cookie (or one that does not parse), or only an access cookie: `signedOut`;
- refresh cookie and the access cookie missing, not verified, or of another `sid`: `stale`;
- verified: `signedIn`. Verification is local, with WebCrypto: `alg` `ES256`, a `kid`, no `crit`, a
  P-256 key from `GET {engineUrl}/auth/.well-known/jwks.json` (`use` `sig`), `aud` = `audience`,
  `iss` = `issuer` when configured, `exp` within 30 s of leeway, `nbf` (when present) at most 30 s
  ahead, `iat` at most 60 s ahead, `sub` and
  `sid` well formed. The JWKS is cached 10 minutes; an unknown `kid` refetches at most once per 30 s;
  a fetch failure (3 s timeout) is `stale`, never a throw.
- `live: true` also calls `GET {engineUrl}/auth/sessions` with the token: a 401 is `stale`, a network
  error keeps the local result.

After an [emergency key rotation](auth-area.md#a-compromised-signing-key) the cached JWKS still has
the leaked key for up to 10 minutes, and `getSession` accepts a token signed with it. Restart the app
servers after one. `live: true` is not affected: the engine rejects the token at once.

By default, after a revoke an SSR page can render as signed in for up to 300 s. Scene calls made with
that token are still checked by the engine on every call. After more than 5 minutes idle the access
cookie is gone, so SSR says `stale`: render a "restoring" shell, and the page re-renders once the
browser has restored the session (see the README).

### Client IP

The engine rate-limits by the TCP peer, so behind the proxy every user would share the Next server's
IP bucket (sign-in is 30 per hour per IP). `clientIp(req)` is required (or `"none"`). The value is
forwarded only when it is an IPv4 dotted quad or an IPv6 literal, as exactly one line of
`x-vitral-client-ip` (`clientIpHeader`); the inbound header of that name is never copied.
`clientIpHeader` cannot be a header the proxy already sends or `fetch` controls (`authorization`,
`content-type`, `content-length`, `accept`, `host`, `cookie`, `origin`, `user-agent`, the hop-by-hop ones):
construction throws.

`clientIp` must read a header that your hosting platform sets and overwrites on every request (for
example the one its edge writes from the TCP peer). If the platform passes a browser-sent header
through unchanged, any client can choose its own IP and its own rate-limit bucket. On the engine set:

```
VITRAL_TRUSTED_PROXIES=<the address the engine sees for the Next server>
VITRAL_TRUSTED_PROXY_HEADER=x-vitral-client-ip
```

The proxy writes the only line, so the engine's "rightmost value of the last line" is the proxy's
value. This holds only when Next reaches the engine directly (same private network). A TLS proxy in
front of the engine would become the trusted peer and would let anyone set the header. On
serverless hosting with changing egress addresses there is no address to list; an authenticated
proxy header is an engine follow-up.

### Limits

- One engine replica (the 5 s grace is per process).
- The refresh cookie is on `Path=/` (`__Host-` requires it), so it travels on every app request. Do
  not log the `Cookie` header.
- The engine's `allowedOrigins` must still list the app origin for the WebSocket and for WebAuthn.
- An old webview or privacy tool that strips `Origin` cannot sign in.
- Without `BroadcastChannel` (Safari < 15.4) a tab learns about a sign-out at its next refresh.

## Direct mode

The fallback for a static SPA, which has no server to hold a cookie. `createVitralAuth({ url })` calls
the engine's `/auth/*` routes from the browser, so the page's origin must be in `allowedOrigins`. The
refresh token is in `localStorage` (memory when it cannot be written, or with `storage: "memory"`), where
an XSS or a compromised dependency can read it. Use a strict CSP, keep third-party scripts off the
origin, and move to proxy mode when the app gets a server.

The sections below apply to both modes unless they say otherwise. "Storage" is the shared
`localStorage` record in direct mode; in proxy mode each tab's record is in memory and the shared state is
the cookie (see [Races](#races)).

## Routes it calls

| Route | Body | Answer it reads |
|---|---|---|
| `POST /auth/password/sign-up` | `{ email, password, botToken? }` | `{ id, browserSecret }` (and `message`) |
| `POST /auth/password/verify` | `{ id, browserSecret, code }` | tokens or `{ mfaRequired, id, mfaToken }` |
| `POST /auth/password/sign-in` | `{ email, password }` | tokens or the MFA challenge |
| `POST /auth/password/recovery` | `{ email, botToken? }` | `{ id, browserSecret }` |
| `POST /auth/password/recovery/complete` | `{ id, browserSecret, code, newPassword }` | `{ ok }` |
| `POST /auth/password/change` | bearer + `{ currentPassword, newPassword }` | `{ ok }`; the user's other sessions are closed, this one stays |
| `POST /auth/totp/verify` | `{ id, mfaToken, code }` or `{ …, backupCode }` | tokens |
| `POST /auth/email/{magic,otp}` | `{ email }` | `{ id, browserSecret }` (and `message`), known address or not |
| `POST /auth/email/{magic,otp}/complete` | `{ id, browserSecret, code }` | tokens or the MFA challenge |
| `POST /auth/oauth/{google,github,claude}/start` | `{}` | `{ authorizationUrl, state, nonce, codeVerifier }` |
| `POST /auth/oauth/{google,github,claude}/callback` | `{ code, state, codeVerifier, nonce }`, and `iss` for Claude | tokens or the MFA challenge |
| `POST /auth/token/refresh` | `{ refreshToken }` | `{ accessToken, refreshToken }` |
| `POST /auth/sign-out` | bearer | `{ ok }`; a second call is 401 `NOT_LOGGED_IN` |
| `GET /auth/account` | bearer | `{ userId, email, emailVerified, hasPassword, totpEnabled, passkeyCount, providers }` |
| `GET /auth/sessions` | bearer | `{ sessions: [{ id, createdAt, expiresAt, lastSeenAt, device, current }] }` |
| `POST /auth/sessions/revoke` | bearer + `{ sessionId }` | `{ ok }`; another user's id is 404 |
| `POST /auth/sessions/revoke-others` | bearer | `{ ok, revoked }`; closes the user's other sessions, this one stays |
| `POST /auth/totp/enroll` | bearer (recent) + `{}` | `{ secret, otpauthUri }` |
| `POST /auth/totp/enroll/complete` | bearer (recent) + `{ code }` | `{ backupCodes }` |
| `POST /auth/totp/verify` | bearer + `{ code }` or `{ backupCode }` | `{ accessToken }`; step-up of this session |
| `POST /auth/totp/backup/regenerate` | bearer + `{ code }` | `{ backupCodes }` |
| `POST /auth/totp/remove` | bearer + `{ code }` or `{ backupCode }` | `{ ok }` |
| `POST /auth/passkey/register/start` | bearer (recent) + `{}` | `{ id, publicKey }` |
| `POST /auth/passkey/register/complete` | bearer (recent) + `{ id, credential, name? }` | `{ id, name }` |
| `POST /auth/passkey/authenticate/start` | bearer + `{ stepUp: true }` | `{ id, publicKey }` |
| `POST /auth/passkey/authenticate/complete` | bearer + `{ id, credential }` | `{ accessToken }`; step-up of this session |
| `POST /auth/passkey/list` | bearer + `{}` | `{ passkeys: [{ id, name, transports, createdAt, credentialId }] }` |
| `POST /auth/passkey/rename` | bearer + `{ id, name }` | `{ id, name }` |
| `POST /auth/passkey/remove` | bearer (recent) + `{ id }` | `{ ok }` |

"Recent" is a sign-in or a step-up from the last 10 minutes. Otherwise the answer is 401
`reauthentication required` (`reauth_required`).

Requests go with `content-type: application/json`, `credentials: "omit"` (`"same-origin"` in proxy
mode), `cache: "no-store"`, `redirect: "error"`, and a 6 s timeout (3 s for `/auth/token/refresh`, `refreshTimeoutMs`). Errors are `{ "error": "<text>" }`; the client maps the
exact text (`ENGINE_ERRORS` in `client/auth/errors.ts`). A test reads the engine sources and fails if
a mapped text disappears from `src/auth_flow.rs`, `auth_session.rs`, `auth_http.rs`, `auth_totp.rs`,
`auth_password.rs`, `auth_oauth.rs`, `auth_passkey.rs` or `auth_bot.rs`.

`botToken` is for an engine with [bot protection](auth-area.md#bot-protection):
`auth.signUp.password({ email, password, botToken })` and `auth.recovery.start({ email, botToken })`.
The page gets it from the challenge widget (Turnstile's `cf-turnstile-response`). The client sends the
field only when it is given and does not store it. The proxy forwards the body as it came, so both
modes work the same and the app's server needs no secret. Without the option in the engine the field
is ignored. The errors are `bot_check_required` (400), `bot_check_failed` (403: reset the widget and
send a new token) and `bot_check_unavailable` (503: the engine could not check; try again later with a
new token). In proxy mode the verifier gets the browser's address only with the
[client IP](#client-ip) setup.

The access token is decoded without verification for `sub`, `sid`, `iss`, `iat`, `exp`, and
`amr`/`auth_time` when present. Its local expiry is `receivedAt + (exp − iat)·1000 − 5000`, so clock
skew between the server and the browser does not matter.

## How refresh is serialized

The engine's 5 s grace (a second present of a redeemed token returns the same successor) lives only
in the memory of the process that rotated. It is a safety net for a lost response, not for two tabs
racing. The client makes the race impossible:

1. One refresh promise per tab.
2. A lock per deployment across tabs: Web Locks, else a `localStorage` lease (best-effort, renewed
   while held; a waiter takes it only after its `until` passes, or after 15 s when storage cannot
   hold the lease at all), else in-process.
3. Inside the lock, re-read storage. If another tab already rotated, adopt its token without a
   network call.
4. Write the new record to storage before releasing the lock, then tell the other tabs (a message
   with no tokens). This also happens when the tab was disposed while the request was in flight.
   If the write throws (quota), the tab keeps the record in memory and uses it, so it never presents
   the redeemed refresh token again. The other tabs still read the old record, and one that
   refreshes with it after the grace ends the session (reuse).
5. A forced refresh (`VitralClient` asks for one 30 s before `exp`, or on `token expired`) gets the
   stored token only if more than half its life is left and it was not already given to a forced
   call in that tab.

Each tab also schedules a proactive refresh at `expiresAt − 60 s − random·20 s`. The first tab to
fire rotates; the others adopt from storage.

## Terminal versus transient

| Answer | Client |
|---|---|
| 401 `NOT_LOGGED_IN` (reuse detected, session revoked or user disabled) | sign out locally in every tab |
| 401 `session inactive` | sign out locally |
| 401 `invalid refresh` (token deleted: sign-out, recovery, admin revoke, or a forgotten grace) | re-read storage; adopt a newer token if another tab has one, otherwise sign out |
| network error or 5xx | retry inside the lock at +300 ms and +1 s while the retry leaves at most 4 s after the first attempt (inside the 5 s grace; after a 3 s timeout that is one retry at about 3.3 s), then backoff (2 s doubling to 60 s, and on `online`); keep the tokens and stay signed in |
| 409 `too many outstanding refresh tokens`, 429, other 4xx | backoff, stay signed in |

Signing out locally removes the record, posts `signedOut` with the session id, and sets the state.
`POST /auth/sign-out` runs after the local sign-out, with an access token that has more than 10 s
left (refreshed under the lock if not). A 200 or a 401 `NOT_LOGGED_IN` is `serverRevoked: true`.

A revocation from elsewhere reaches the browser over the WebSocket: the engine pushes
`NOT_LOGGED_IN` to each subscription, `VitralClient.onAuthError` reports it, the auth client checks
the session once (refresh → `invalid refresh`), and every tab signs out. Without a WebSocket the
next refresh (within about five minutes) ends the same way.

## Sign-in

A token response is accepted under the same lock. If a different session is already stored, the
client sends a best-effort `POST /auth/sign-out` for it first, so abandoned sessions do not fill the
cap of 100 per user. An MFA challenge writes nothing.

## Email sign-in and OAuth

- `auth.email.start({ email, kind: "magic" | "otp" })` returns `{ id, browserSecret }`, whether or
  not the address exists. `auth.email.complete({ id, browserSecret, code, kind })` returns
  `signedIn` (tokens accepted under the lock, like a password sign-in) or `mfaRequired`.
- `auth.oauth.start({ provider: "google" | "github" | "claude" })` returns `{ authorizationUrl, state, nonce,
  codeVerifier }`. `auth.oauth.callback({ provider, code, state, codeVerifier, nonce, iss? })` returns
  `signedIn` or `mfaRequired`. `iss` is the parameter of that name in the redirect. Claude needs it, and
  without it the engine answers `invalid issuer` ([sign-in-with-claude.md](sign-in-with-claude.md)). It is
  sent only when you pass it.
- The kind and the provider are part of the path: any other value is a `bad_request` error and
  nothing is sent.
- The client keeps none of these values. Where the browser holds `browserSecret`, `state`, `nonce`
  and `codeVerifier` between the start and the completion is up to the app (`@vitral-dev/auth-ui`
  does it, see below). `codeVerifier`, `nonce` and `state` are redacted from error messages like the
  other secrets.
- New error codes for texts that used to be `rejected`: `email_not_verified` (`email no
  verificado`), `account_linked` (`this account is already linked`, `could not link the account`),
  `oauth_invalid` (`state`, `pkce`, `invalid nonce`, `invalid issuer`), `provider_unavailable`, `expired` (`solicitud
  expired`), `method_unavailable` (`oauth is not configured`, `passkey is not configured`),
  `factor_active`, `reauth_required`, `too_many_passkeys`, and `bad_request` (`invalid data`).

## Account, TOTP and passkeys

`auth.getAccount()`, `auth.totp.*` and `auth.passkeys.*` are the same in both modes. The client checks the
shape of each answer (`internal` when it does not match) and never stores the TOTP secret, the backup codes
or a credential. It does not run the WebAuthn ceremony: `publicKey` is handed over as the engine sent it.

A step-up (`totp.stepUp`, `passkeys.stepUpComplete`) returns only `{ accessToken }`: a token of the same
session with `amr` and `auth_time`. `acceptSignInResponse` does not take it, because it opens sessions.
`acceptStepUpResponse` does, under the refresh lock:

1. It reads the stored record again. No record (a sign-out while the request was in flight) is `not_logged_in`.
2. The token's `sub`, `sid` and `iss` must be the record's. Otherwise it is `session_inactive` and nothing
   is written, so a step-up cannot switch the user or the session.
3. It replaces the access token and its expiry, keeps the refresh token, and tells the other tabs. A
   `refreshToken` in the answer is ignored.

In proxy mode the proxy has already swapped the access cookie for the same session, and the browser's
in-memory token is the same one. In direct mode the other tabs read the new token from storage. A refresh
does not carry `amr` or `auth_time`, so the proof lasts until the next one, about 4 minutes at most.

Not in the client: signing in with a passkey and no password. Use `auth.request(...)` with
`auth.acceptSignInResponse(...)`. It goes through the proxy the same way.

## UI forms (`@vitral-dev/auth-ui`)

`ui/auth-ui/` is a private React package of headless forms over an `AuthClient` interface, with a
Vitral adapter (this client, proxy or direct) and a structural Better Auth adapter. See
`ui/auth-ui/README.md`. What each form calls on Vitral:

| Form | Routes |
|---|---|
| `SignInForm` | `/auth/password/sign-in` |
| `SignUpForm` → `VerifyEmailForm` | `/auth/password/sign-up`, then `/auth/password/verify` with the 8-digit code |
| `PasswordResetRequestForm` → `PasswordResetForm` | `/auth/password/recovery`, then `/auth/password/recovery/complete` |
| `EmailSignInForm kind="otp"` | `/auth/email/otp`, then `/auth/email/otp/complete` |
| `EmailSignInForm kind="magic"` → `MagicLinkCallback` | `/auth/email/magic`; the link page calls `/auth/email/magic/complete` |
| `TwoFactorForm` | `/auth/totp/verify` (code or backup code) |
| `OAuthButtons` → `OAuthCallback` | `/auth/oauth/{p}/start`; the redirect URI page calls `/auth/oauth/{p}/callback` |
| `SignOutButton` | `/auth/sign-out` |

The account and security screens use a second interface, `AccountClient`, with its own adapter over the
same client (`createVitralAccountAdapter({ auth, methods })`):

| Screen | Routes |
|---|---|
| `AccountProfile` | `GET /auth/account` (read-only) |
| `ChangePasswordForm` | `/auth/password/change` |
| `SessionsList` | `GET /auth/sessions`, `/auth/sessions/revoke`, `/auth/sessions/revoke-others` |
| `TotpSettings` | `/auth/totp/enroll`, `/auth/totp/enroll/complete`, `/auth/totp/backup/regenerate`, `/auth/totp/remove` |
| `PasskeySettings` | `/auth/passkey/list`, `/auth/passkey/register/start`, `/auth/passkey/register/complete`, `/auth/passkey/rename`, `/auth/passkey/remove` |
| `StepUpForm` | `/auth/totp/verify`, or `/auth/passkey/authenticate/start` and `/complete` with `stepUp` |

On `reauth_required` they show `StepUpForm` and repeat the call once. The TOTP secret and the backup
codes stay in React memory while they are on screen.

The forms do not render a bot challenge or send `botToken` yet. With bot protection on in the engine,
`SignUpForm` and `PasswordResetRequestForm` get `bot check required`: call `auth.signUp.password` and
`auth.recovery.start` from your own form.

Where the browser-held secrets live:

- **Sign-up, recovery and email OTP** (`id`, `browserSecret`): React memory only, inside the pending
  value the form holds. A reload starts over.
- **Magic link** (`id → browserSecret`): `localStorage`, key `vitral-auth-ui:v1:magic:<id>`, 1 hour
  (the engine's TTL), at most 5 entries, deleted on success, kept after a wrong code (the engine
  keeps that row too). The email click opens a new tab, so `sessionStorage` would not reach it.
  A link opened in another browser is `wrong_browser`. XSS can read it, the same trade-off as the
  refresh token in direct mode.
- **OAuth** (`state → provider, nonce, codeVerifier`): `sessionStorage`, key
  `vitral-auth-ui:v1:oauth:<state>`, 10 minutes, read once and deleted before the callback request.
  A callback opened in another tab is `oauth_failed`.
- **MFA challenge** (`id`, `mfaToken`): React memory only. `SignInFlow` and `SignUpFlow` swap to the
  second-factor form in place.
- Never in a URL, and never the code from the email.

## Org hooks (`client/orgs`, `@vitral-dev/auth-ui/orgs`)

For `scenes/orgs/orgs.ts` (`docs/operations/orgs.md`). They talk to the engine over the
`VitralClient` WebSocket (`subscribe` and `mutation`), not over `/auth/*`, so they work the same
with a direct client, the proxy, or a provider JWT.

- `client/orgs` (`@vitral-dev/orgs`, no dependencies, no React): `ORGS_FUNCTIONS`, the types of the
  scene's `returns`, `ORGS_ROLES`, `ORGS_PERMISSIONS`, `assignableRoles`, `ORGS_SCENE_ERRORS` (engine
  text → code, checked against the scene by a test), `createOrgsClient(client)` (`watch*` live reads
  that pass `onError` through, so a removed member sees `forbidden`; every mutation returns
  `{ ok, value } | { ok: false, error: { code, message, maybeApplied? } }`), `invitationRefFromUrl`
  and `activeOrgStore()` (`localStorage` key `vitral-orgs:v1:active`, synced across tabs by the
  `storage` event, memory when storage is missing).
- `@vitral-dev/auth-ui/orgs`: `<OrgsProvider client activeOrgId? onActiveOrgChange?>`,
  `useOrganizations`, `useActiveOrganization` (`{ org, setActive }`, checked against `orgs:mine`:
  the stored choice, else the first org by name, else `null`; with `activeOrgId` the app owns it,
  by id or slug, with no fallback), `useOrganization`, `useOrgPermissions`, `useMembers(orgId,
  { pageSize })` (`loadMore` grows `numItems` up to 1000 on one subscription), `useInvitations`,
  `useMyInvitations`, `useInvitationPreview(ref)` and `useOrgActions()`. Forms:
  `CreateOrganizationForm`, `InviteMemberForm`, `MemberRoleForm` (role options come from
  `orgs:myPermissions`), and `InvitationAccept` (preview, accept or decline). Screens:
  `OrganizationMembers`, made of `MembersList` (role change and remove), `InviteMemberForm`,
  `InvitationsList` (send again, cancel) and `LeaveOrganization`; each hides what the caller may not
  do. They use the slots, classNames and catalogs of `AuthUIProvider` (form names `orgs-create`,
  `orgs-invite`, `orgs-role`, `orgs-invitation`, `orgs-members`, `orgs-invitations`, `orgs-leave`;
  messages under `orgs.*`).

The invitation link carries its token in the URL fragment (`/invitation/{orgId}/{invitationId}#token`):
it never reaches the app server or a `Referer`, and the hooks never store it.
