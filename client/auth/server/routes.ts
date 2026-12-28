/**
 * Routes the proxy forwards to the engine. It is an explicit list, not a generic `/auth/*`: the
 * proxy holds a credential and rewrites responses, so it does not forward routes nobody reviewed.
 * `routes.test.ts` compares it with `src/server.rs`: a new engine route fails until it is
 * added here or to `EXCLUDED_ROUTES`.
 */
export type RouteKind = "refresh" | "signout" | "plain";

export interface ProxyRoute {
  method: "GET" | "POST";
  kind: RouteKind;
}

const post = (kind: RouteKind = "plain"): ProxyRoute => Object.freeze({ method: "POST", kind });

export const PROXY_ROUTES: ReadonlyMap<string, ProxyRoute> = new Map<string, ProxyRoute>([
  ["/auth/token/refresh", post("refresh")],
  ["/auth/sign-out", post("signout")],
  ["/auth/account", Object.freeze({ method: "GET", kind: "plain" } as const)],
  ["/auth/sessions", Object.freeze({ method: "GET", kind: "plain" } as const)],
  ["/auth/sessions/revoke", post()],
  ["/auth/sessions/revoke-others", post()],
  ["/auth/password/sign-up", post()],
  ["/auth/password/verify", post()],
  ["/auth/password/sign-in", post()],
  ["/auth/password/recovery", post()],
  ["/auth/password/recovery/complete", post()],
  ["/auth/password/change", post()],
  ["/auth/oauth/google/start", post()],
  ["/auth/oauth/google/callback", post()],
  ["/auth/oauth/github/start", post()],
  ["/auth/oauth/github/callback", post()],
  ["/auth/oauth/claude/start", post()],
  ["/auth/oauth/claude/callback", post()],
  ["/auth/email/magic", post()],
  ["/auth/email/magic/complete", post()],
  ["/auth/email/otp", post()],
  ["/auth/email/otp/complete", post()],
  ["/auth/totp/enroll", post()],
  ["/auth/totp/enroll/complete", post()],
  ["/auth/totp/verify", post()],
  ["/auth/totp/backup/regenerate", post()],
  ["/auth/totp/remove", post()],
  ["/auth/passkey/register/start", post()],
  ["/auth/passkey/register/complete", post()],
  ["/auth/passkey/authenticate/start", post()],
  ["/auth/passkey/authenticate/complete", post()],
  ["/auth/passkey/list", post()],
  ["/auth/passkey/rename", post()],
  ["/auth/passkey/remove", post()],
]);

/**
 * Engine `/auth/*` routes the proxy does not forward: the JWKS is public and `getSession` fetches
 * it from the engine directly. The GET variants of the email routes (`ignore_get`) are not
 * forwarded either: the browser only sends POST.
 */
export const EXCLUDED_ROUTES: readonly string[] = Object.freeze(["/auth/.well-known/jwks.json"]);
