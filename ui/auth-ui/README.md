# @vitral-dev/auth-ui

Headless React auth forms with es/en catalogs, over an `AuthClient` interface. The same forms run
on Vitral native auth (`client/auth`, through the HttpOnly cookie proxy or direct) and on Better Auth.
Also the account, security and organization screens of a signed-in user.
Licensed under MIT. Build and tarball check: `scripts/sdk/`.

## Entries

| Import | What |
|---|---|
| `@vitral-dev/auth-ui/core` | `AuthClient`, `AccountClient`, `AuthResult`, `AuthCapabilities`, `AUTH_ERROR_CODES`, `createTranslator`, `errorMessage`. No React. |
| `@vitral-dev/auth-ui/react` | Forms, account and security screens, `<AuthUIProvider>`, `<AccountProvider>`, slots (`"use client"`). |
| `@vitral-dev/auth-ui/vitral` | `createVitralAdapter`, `createVitralAccountAdapter`, the pending store. The only entry that loads `@vitral-dev/auth` (`client/auth`). |
| `@vitral-dev/auth-ui/better-auth` | `createBetterAuthAdapter`. Structural: it does not import `better-auth`. |
| `@vitral-dev/auth-ui/orgs` | Org provider, hooks, forms and member management over `@vitral-dev/orgs` (`client/orgs`) (`"use client"`). |
| `@vitral-dev/auth-ui/messages/{en,es}.json` | The catalogs. |
| `@vitral-dev/auth-ui/styles/claude-button.css` | The look of the Claude button. Only for apps that offer Claude ([Styling](#styling)). |

No runtime dependencies. Peers: `react` and `react-dom` ^19.2; `@vitral-dev/auth` (for `./vitral`)
and `@vitral-dev/orgs` (for `./orgs`) are optional peers, so a Better Auth app installs neither.

## `AuthClient`

Flat methods, each resolving to `{ ok: true, value } | { ok: false, error }` and never rejecting:
`signInWithPassword`, `signUpWithPassword`, `verifyEmail`, `resendVerification`,
`requestPasswordReset`, `resetPassword`, `sendEmailSignIn`, `completeEmailSignIn`, `verifyMfa`,
`startOAuth`, `completeOAuth`, `signOut`. A method the backend cannot do returns
`method_unavailable`; forms hide that path by reading `capabilities` (password, sign-up name field,
code or link verification, resend, recovery, magic link, email OTP, email code length, OAuth
providers and callback host, MFA methods, minimum password length).

Because it is flat, an app can replace one method:
`{ ...createBetterAuthAdapter(authClient), signInWithPassword: viaServerAction }`.

A second factor is not an error: a sign-in returns `{ status: "mfaRequired", challenge }`. The
challenge and the `Pending` value of a sign-up, recovery or OTP are opaque and serialise to
`"[pending]"`.

This `AuthClient` is not the type of the same name in `client/auth`: that one is the Vitral
client the Vitral adapter wraps.

## Error codes

`invalid_credentials`, `invalid_email`, `password_too_short`, `password_too_long`,
`email_not_verified`, `provider_email_unverified`, `email_taken`, `account_conflict`,
`invalid_code`, `expired`, `wrong_browser`, `oauth_failed`, `rate_limited` (with
`retryAfterSeconds` when the backend said), `account_disabled`, `session_limit`, `not_signed_in`,
`method_unavailable`, `misconfigured`, `network`, `unknown`.

Only the account screens get: `invalid_password` (the current one), `password_mismatch`,
`invalid_name`, `reauth_required`, `factor_active`, `too_many_passkeys`, `passkey_cancelled`,
`passkey_unsupported`, `passkey_exists`, `passkey_failed`.

`detail` is for developers (logs, `onError`): the backend code, or the Vitral server text of an
unmapped 400 such as a `createUser` throw. It is never rendered by default and never holds a request
value. To show it, pass `renderError`.

## Forms

| Component | Props (plus `client?`, `className?`, `onError?`) |
|---|---|
| `SignInForm` | `onSignedIn`, `onMfaRequired(challenge)`, `defaultEmail?`, `footer?` |
| `SignUpForm` | `onVerificationRequired({ pending, email })`, `onSignedIn`, `onMfaRequired` |
| `VerifyEmailForm` | `pending`, `email`, `onSignedIn`, `onMfaRequired`, `onRestart?` |
| `PasswordResetRequestForm` | `onSent?`, `onDone?` (code mode moves in place to the reset step) |
| `PasswordResetForm` | `pending` or `token`, `onDone` |
| `EmailSignInForm` | `kind: "magic" \| "otp"`, `onSignedIn`, `onMfaRequired` |
| `MagicLinkCallback` | `params` (the app parses `?id&code`), `onSignedIn`, `onMfaRequired` |
| `TwoFactorForm` | `challenge`, `onSignedIn`, `defaultMethod?` |
| `OAuthButtons` | `providers?`, `onRedirect?` (default `location.assign`), `claudeButtonTheme?` (`light` or `dark`) |
| `OAuthCallback` | `provider`, `params` (the whole redirect URI query), `onSignedIn`, `onMfaRequired` |
| `SignOutButton` | `onSignedOut` (always called: the local session is gone either way) |
| `SignInFlow` / `SignUpFlow` | `onSignedIn`, `show?` — sign-in → 2FA, sign-up → verify → 2FA, in place |

The app always navigates; forms only call back. Rules every form follows:

- Password inputs are uncontrolled, read with `FormData` at submit and cleared after every
  answer. They are never in React state, never logged and never in an error.
- One submit at a time. While a call is in flight the form has `aria-busy="true"` and the submit is
  disabled.
- An error is a `role="alert"` that takes focus. An error tied to one input (`invalid_email`,
  `password_too_short`/`_long`, `invalid_code`) sets `aria-invalid` and `aria-describedby` on it.
  Notices are `role="status"`. A step that replaces another moves focus to its heading.
- `autocomplete`: `email`, `current-password`, `new-password` (with `minLength`), `one-time-code`
  (`inputMode="numeric"`, 6 digits for TOTP, `capabilities.emailCodeLength` for email codes), `name`.
- A bad email shape, a code of the wrong length or a new password under the minimum fail locally,
  without a request.
- `MagicLinkCallback` and `OAuthCallback` submit once on mount, also under `StrictMode`.

## Account and security screens

For a signed-in user. They call an `AccountClient`, not the `AuthClient`: a flat interface of its own,
so a sign-in adapter does not have to implement it. `createVitralAccountAdapter` is the one here; there
is none for Better Auth, so such an app writes its own or leaves these screens out.

```tsx
import { AccountProfile, AccountProvider, AuthUIProvider, SecuritySettings } from "@vitral-dev/auth-ui/react";
import { createVitralAccountAdapter } from "@vitral-dev/auth-ui/vitral";

// Once, next to the sign-in adapter and over the same `auth`.
const account = createVitralAccountAdapter({ auth, methods: ["password", "totp", "passkey"] });

<AuthUIProvider client={client} locale="es">
  <AccountProvider key={userId} client={account}>
    <AccountProfile />
    <SecuritySettings onSignedOut={() => location.assign("/sign-in")} />
  </AccountProvider>
</AuthUIProvider>;
```

`AccountProvider` reads the account once for all its screens, and a change in one refreshes the others.
A screen on its own takes `client={account}` instead. Create the client once, not on every render, and
key the provider on the user, so that nothing of one user is on screen for the next.

| Component | Props (plus `client?`, `className?`, `onError?`) | What |
|---|---|---|
| `AccountProfile` | | User ID, email and whether it is verified, password set or not, linked providers. Read-only: the engine has no route that changes the email or a profile. |
| `ChangePasswordForm` | `onChanged?`, `confirm?` (default true) | Current and new password, and the new one again (compared here). The engine signs out the other sessions, and the screen says so. |
| `SessionsList` | `onSignedOut` | Device, last use and start of each session, with this one marked. Signs out one, or all the others. `onSignedOut` runs when it was this one. |
| `TotpSettings` | `renderQr?` | Turn on (key and `otpauth://` URI as text, a code, then the backup codes, once), new backup codes, turn off. |
| `PasskeySettings` | | List, add (with the browser's prompt), rename, remove. |
| `SecuritySettings` | `onSignedOut`, `renderQr?` (no `className`) | The four above, one under the other. |
| `StepUpForm` | `onDone`, `onCancel?`, `focusHeading?` | The proof the others ask for. For your own sensitive actions. |

- A screen whose capability is off (`methods`) renders nothing.
- **Recent sign-in.** Turning TOTP on, and adding or removing a passkey, need a sign-in from the last 10
  minutes. When the engine answers `reauth_required` the screen shows `StepUpForm`: an authenticator or
  backup code if TOTP is on, a passkey if there is one and this browser can use it. Then it repeats the
  action, once. If that is refused again it is an error, with no second prompt. With neither factor
  the screen asks the user to sign out and sign in again.
- **Adding a passkey after a passkey step-up** opens two browser prompts for one click, and Safari may
  refuse the second. The screen then says no passkey was added, and the next click works, because the
  sign-in is recent by then.
- **QR code.** There is no QR dependency: `renderQr={(uri) => <QRCode value={uri} />}` draws it with the
  component of your choice. The URI holds the secret, so do not send it to an image service.
- The TOTP secret and the backup codes are in React state while they are on screen, and nowhere else.
- Closing the browser's passkey prompt is a notice, not an error, and does not reach `onError`.
- Without WebAuthn (an old browser, or a page that is not HTTPS) the list still works and a notice
  takes the place of the add form.
- Removing a passkey asks first, in place: no dialog and no `window.confirm`.
- `passkey` in `methods` needs `rpID` in `auth.config.json`
  ([auth area](../../docs/operations/auth-area.md#passkeys)).

## Styling

No CSS and no Tailwind, with [one exception](#the-claude-button). Two hooks:

- **Slots**: `<AuthUIProvider components={{ Button, Input }}>`. Slots are `Form`, `Button`, `Input`,
  `Select` (only the org forms use it), `Field`, `Alert`, `Notice`, `Divider`; the default is
  `htmlAuthUI`. A slot must forward
  `data-vitral-auth-part`, `className`, `type`, `disabled` and the ARIA props to the real element.
  `Button` also gets an `aria-label` where several share a text ("Sign out Chrome on macOS, …").
- **Class hooks**: every element carries `data-vitral-auth-part="<form>.<element>"`
  (`sign-in.input`, `two-factor.submit`, …). `classNames={{ input: "…", "sign-in.submit": "…" }}`
  adds classes: a bare element applies to every form, a full part to one. The account and org screens
  are a `section` (`sessions.section`) with `list`, `item`, `term`, `detail` and `code` parts, and may
  hold a `form`. Their names: `account`, `change-password` (a form itself), `sessions`, `totp`,
  `passkeys`, `step-up` (a form itself), `orgs-members`, `orgs-invitations`, `orgs-leave`.

### The Claude button

Anthropic fixes how its button looks: only the size and the light or dark version may change. So
`OAuthButtons` draws it as a component of its own. It does not use the `Button` slot, `classNames` do
not reach it, and its part is `oauth.claude`, not `oauth.button`. Its CSS is Anthropic's, in a file
that you load if you offer Claude:

```ts
import "@vitral-dev/auth-ui/styles/claude-button.css";
```

- `<AuthUIProvider claudeButtonTheme="dark">`, or the prop on `OAuthButtons`, gives the dark button.
  The default is `light`: pass the theme of your page.
- To resize it, set only `font-size` on `.claude-button`.
- A rule of yours for every `button` can still change it. Make it skip `.claude-button`.

## i18n

`<AuthUIProvider locale="es-MX" messages={{ es: { signIn: { title: "Entrar" } } }}>`. Lookup:
overrides for the exact locale, overrides for its language, the bundled catalog for the language,
bundled `en`, then the key. Overrides merge key by key. Interpolation is `{name}`, no ICU.

`oauth.claude` is "Continue with Claude" in both catalogs: Anthropic approves a list of phrases, and
it has no translations. An override must be one of
[them](../../docs/operations/sign-in-with-claude.md#4-the-button).

## Vitral

For an app with a server (Next.js, SvelteKit, Remix, Hono, Express, Bun, …), use the HttpOnly cookie
proxy: the refresh token never reaches JavaScript. Mount `createVitralAuthServer` on `/api/auth`
([server route](../../client/auth/README.md#apps-with-a-server-httponly-cookie-proxy)), then in the browser:

```ts
import { createVitralProxyAuth } from "@vitral-dev/auth";
import { createVitralAdapter } from "@vitral-dev/auth-ui/vitral";

const auth = createVitralProxyAuth({ url: "https://api.example.com", basePath: "/api/auth" });
const client = createVitralAdapter({ auth, methods: ["password", "magic", "otp", "google", "totp"] });
```

With server rendering, create both lazily in the browser, as the
[client README](../../client/auth/README.md#2-the-browser-client) shows.

A static SPA without a server uses direct mode, `createVitralAuth({ url })`, with the same adapter. The
refresh token is then in `localStorage`, where an XSS can read it
([trade-off](../../client/auth/README.md#static-spas-without-a-server-direct-mode)).

- `methods` must match `native.methods` in `auth.config.json`: there is no discovery route.
  Default `["password"]`. `totp` does not have to be listed for `TwoFactorForm` to work: the verify
  route does not check `methods`.
- Sign-up has no name field (`createUser` receives `{ email }`), and verification is an 8-digit code
  typed in the same tab. There is no resend route.
- **Magic link**: `sendEmail` receives `{ email, template: "magic", code, id }`. Build the link to an
  app page as `https://app.example.com/auth/magic?id=<id>&code=<code>`; that page renders
  `<MagicLinkCallback params={{ id, code }}>`. The browser that asked for the link holds
  `browserSecret` in `localStorage` (1 hour, deleted on success); another browser gets
  `wrong_browser`.
- **OAuth**: set the provider's redirect URI (`VITRAL_OAUTH_*_REDIRECT_URI`) to an app page that
  renders `<OAuthCallback provider params={…}>`. Pass the whole query of the redirect as `params`: it has
  `code` and `state`, or `error`, and Claude also needs its `iss`. `state`, `nonce` and `codeVerifier`
  stay in `sessionStorage` for 10 minutes and are read once. Claude has a
  [setup page](../../docs/operations/sign-in-with-claude.md).
- **MFA**: the challenge (`id`, `mfaToken`, 5 minutes in the engine) lives in React memory only.
  Use `SignInFlow`/`SignUpFlow`, which swap to `TwoFactorForm` in place. An app that routes to its
  own two-factor page must keep the challenge in its own state: it survives a client-side
  navigation, not a reload.
- Both modes use the same adapter and the same browser store; the proxy only holds cookies.

## Better Auth

```ts
import { createBetterAuthAdapter } from "@vitral-dev/auth-ui/better-auth";

const client = createBetterAuthAdapter(authClient, {
  providers: ["google", "github"],          // what the server has configured
  callbackURL: "/dashboard",
  resetRedirectTo: "/reset-password",        // page that renders <PasswordResetForm token>
});
```

- `BetterAuthClientLike` is structural; the app's `tsc` checks that its `authClient` fits it, which
  is where a renamed Better Auth method shows up.
- `twoFactorRedirect` becomes `mfaRequired` (the state is in Better Auth's cookie). Drop the
  `onTwoFactorRedirect` navigation from the client plugin.
- Verification, magic links, password reset and the OAuth callback are links handled by the Better
  Auth server (`emailVerification: "link"`, `magicLink: "server"`, `oauthCallback: "server"`).
  Email OTP uses `emailOtp.sendVerificationOtp` and `signIn.emailOtp`.
- `claude` in `providers` needs a Claude provider with the id `claude` on your Better Auth server. This
  package does not configure one.
- `requestPasswordReset` is used when present, else the older `forgetPassword`.
- Error codes are a table (`BETTER_AUTH_ERRORS`); an unknown code is `unknown` with the code as
  `detail`. `RATE_LIMITED` reads `error.retryAfter`.
- Logic that only runs on the server (a ban message from a database check, a custom rate-limit
  plugin, saving the locale or a checkout intent) is kept by overriding the method with a
  non-redirecting server action.

## Orgs

`@vitral-dev/auth-ui/orgs` is for `scenes/orgs/orgs.ts` (`docs/operations/orgs.md`). The core (names,
types, roles, error codes, `createOrgsClient`, `activeOrgStore`) is `client/orgs`, reached only
through `src/vitral/orgs.ts`; it has no React, so there is one copy of React. It does not need an
`AuthClient`: it talks over the `VitralClient` WebSocket.

```tsx
<AuthUIProvider client={auth} locale="es">
  <OrgsProvider client={vitralClient}>
    <App />
  </OrgsProvider>
</AuthUIProvider>
```

- `OrgsProvider` takes a `VitralClient` (or an `OrgsClient`). Without `activeOrgId` the active org
  lives in `localStorage` (`vitral-orgs:v1:active`, synced across tabs); with it (an id or a slug,
  for URL-slug apps) the app owns it and `setActive` only calls `onActiveOrgChange`.
- Hooks: `useOrganizations`, `useActiveOrganization` (`{ org, setActive }`; `undefined` while
  loading; the stored org, else the first by name, else `null`), `useOrganization`,
  `useOrgPermissions`, `useMembers(orgId, { pageSize })` (`loadMore`, up to 1000),
  `useInvitations`, `useMyInvitations`, `useInvitationPreview(ref)`, `useOrgActions()` (every
  mutation, `{ ok, value } | { ok: false, error }`). Each read is `{ data, error, isLoading }`;
  `error.code` is an `OrgsErrorCode` (`forbidden` when the member was removed).
- Forms: `CreateOrganizationForm` (a blank slug comes from the name; the new org becomes active),
  `InviteMemberForm` and `MemberRoleForm` (role options from `orgs:myPermissions`; hidden when
  there is nothing to assign), `InvitationAccept` (preview, accept, decline; give it
  `invitationRefFromUrl(location.href)`). Form names `orgs-create`, `orgs-invite`, `orgs-role`,
  `orgs-invitation`; the role is a `Select` slot (part `select`). Messages under `orgs.*`, with
  one per error code in `orgs.errors`.
- Member management: `OrganizationMembers` (`orgId`, `currentUserId?`, `pageSize?`, `onLeft?`) is the
  four pieces below, each usable alone:

  | Component | Props (plus `className?`, `onError?`) | What |
  |---|---|---|
  | `MembersList` | `orgId`, `currentUserId?`, `pageSize?` | Name, email and role, live. Role change and remove on the rows where the caller may. |
  | `InviteMemberForm` | `orgId`, `onInvited?` | Above. |
  | `InvitationsList` | `orgId`, `now?` | Pending invitations: send again, cancel. Hidden, and not read, for a plain member. |
  | `LeaveOrganization` | `orgId`, `onLeft?` | Leave. The only owner reads why they cannot. |

  They hide what the server would refuse: an admin does nothing to an owner and does not send an
  owner's invitation again, and the only owner cannot be demoted or removed. The server still decides,
  and its refusal is an alert. Remove, cancel and leave ask first, in place. `currentUserId` is the
  member's `userId`, `<issuer>|<user id>`: with it the caller's row says "You" and has no remove button
  (that is `LeaveOrganization`).
- Not here yet: org settings (rename, delete), ownership transfer as one step, and the audit viewer.
  The hooks and `useOrgActions()` cover them.

## Not here

- Signing in with a passkey and no password: `PasskeySettings` manages passkeys, and a step-up uses
  them, but no form here starts a session with one.
- Changing the email, a name or a picture, linking or unlinking a provider, setting a first password
  while signed in, and deleting the account: the engine has no such route for the signed-in user.

## Tests

`bun install --frozen-lockfile && bun test`. The shared contract suites run the same scenarios
against the Better Auth fake, Vitral direct and Vitral proxy; `test/vitral.integration.test.tsx`
runs sign-up, TOTP, email OTP, sessions and the password change against the real engine (it needs Postgres and builds the binary
like the `client/auth` tests). DOM tests import Testing Library through `test/dom.tsx`, which
registers happy-dom first.
