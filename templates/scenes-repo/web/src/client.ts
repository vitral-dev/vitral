import { VitralClient } from "@vitral-dev/client";

/** The engine's WebSocket address. */
export const url = import.meta.env.VITE_VITRAL_URL ?? "ws://127.0.0.1:8787";

/** The tenant whose notes the screen shows (the team or organization in a B2B app). */
export const tenantId = import.meta.env.VITE_VITRAL_TENANT_ID ?? "acme";

export const client = new VitralClient(url);

// The engine runs nothing for a socket that has no credential. For development, a guest token from
// the engine repository's scripts/dev-identity.ts, which only a local engine accepts. `MODE` is
// "production" in `vite build` (whatever NODE_ENV says), so this branch and the token are not in a
// production bundle.
//
// For real users, replace the token with your provider's JWT:
//   client.setAuth(async ({ forceRefresh } = { forceRefresh: false }) => getJwtFromYourProvider(forceRefresh));
// With Vitral's native auth, prefer a front end with a server and its HttpOnly cookie proxy: this app is a
// static SPA, so its refresh token would be in localStorage (see "Sign real users in" in web/README.md).
// A server key (`vtk_...`) or the admin token never goes into code the browser runs.
if (import.meta.env.MODE === "development") {
  const token = import.meta.env.VITE_VITRAL_DEV_TOKEN;
  if (token) client.setAuth(() => token);
}
