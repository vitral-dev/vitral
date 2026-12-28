# Sign in with Claude

Vitral Auth can sign people in with their Claude account, next to Google and GitHub. It is off
until you enable it. The routes and the link rules are in
[auth-area.md](auth-area.md#oauth-google-github-and-claude). This page is what an app owner has to
do: create the OAuth app, configure the engine, show the button, publish, and meet Anthropic's terms.

Signing in with Claude is a beta service of Anthropic. Its endpoints, parameters and behavior can
change. Anthropic's documentation is the reference:
[overview](https://platform.claude.com/docs/en/manage-claude/oauth-apps/sign-in-with-claude),
[set up and publish](https://platform.claude.com/docs/en/manage-claude/oauth-apps/sign-in-with-claude-setup),
[buttons](https://platform.claude.com/docs/en/manage-claude/oauth-apps/buttons).

## 1. Create the OAuth app

You need the Admin role in a [Claude Console](https://platform.claude.com/) organization that uses
the first-party Claude API. A claude.ai organization does not work.

1. Open [OAuth apps](https://platform.claude.com/customers/oauth-apps) and click **Create**.
   - **App name**: what people see when they approve the sign-in.
   - **What the app can do**: only **Sign in with Claude for individuals**.
   - **Authentication mode**: a **confidential client**. The engine sends a client secret. It does
     not support a public client or a signed JWT.
   - **Redirect URI**: the page of your app that receives the callback. It must match
     `VITRAL_OAUTH_CLAUDE_REDIRECT_URI` exactly. It must be HTTPS, except on `localhost`,
     `127.0.0.1` and `[::1]`. An app can have up to 10.
2. Accept the [Linked Identity Terms](https://www.anthropic.com/legal/linked-identity-terms) for your
   organization. [Section 6](#6-legal-duties-of-the-app-owner) lists what they ask of you.
3. Copy the client ID.
4. On **Client authentication**, click **Create client secret**. The Console shows it once.
5. On **Appearance**, set the homepage and the logo.

Leave the scopes as they are: `openid`, `email` and `profile`. The engine does not ask for
`offline_access` and stores no Claude token. The ID token can be signed with ES256 (the default) or
RS256: the engine accepts both, so there is nothing to change if you switch.

## 2. Configure the engine

Set the three variables. The secret belongs in the environment of the engine, not in the
repository and not in `auth.config.json`.

| Variable | Value |
|---|---|
| `VITRAL_OAUTH_CLAUDE_CLIENT_ID` | The client ID |
| `VITRAL_OAUTH_CLAUDE_CLIENT_SECRET` | The client secret |
| `VITRAL_OAUTH_CLAUDE_REDIRECT_URI` | The redirect URI you registered |

Then add `"claude"` to `native.methods` in `auth.config.json`:

```json
{ "native": { "methods": ["password", "otp", "google", "claude"] } }
```

(Only `methods` is shown; keep the rest of your `native` object.)

If a variable is missing or malformed the route stays closed and answers `oauth is not configured`.
The endpoint overrides are in [configuration.md](../configuration.md#oauth-google-github-and-claude).

With several engines on one database, update all of them before you enable the method. An older
engine does not have the routes and answers 404.

## 3. The callback page

Claude sends the browser back with `code`, `state` **and `iss`**. The engine requires `iss`
([RFC 9207](https://www.rfc-editor.org/rfc/rfc9207)): without it, or with another value, every
sign-in fails with `invalid issuer`. So pass the whole query, not only `code` and `state`:

```tsx
const params = Object.fromEntries(new URLSearchParams(window.location.search));

<OAuthCallback provider="claude" params={params} onSignedIn={…} onMfaRequired={…} />
```

Without the forms, pass it yourself:

```ts
await auth.oauth.callback({ provider: "claude", code, state, codeVerifier, nonce, iss });
```

If the person declines, or cannot approve the request, the query has `error=access_denied` and no
`code`. Say that the sign-in did not complete and offer another way in. Do not say that they declined.

## 4. The button

`OAuthButtons` in `@vitral-dev/auth-ui` shows the Claude button when the adapter's `methods` include
`claude`. Load its stylesheet once:

```ts
import "@vitral-dev/auth-ui/styles/claude-button.css";
```

Anthropic fixes how the button looks. You may change only its size and whether it is light or dark:

- **Light or dark**: `<AuthUIProvider claudeButtonTheme="dark">`, or the same prop on `OAuthButtons`.
  The default is `light`. The theme of the page is not detected.
- **Size**: set `font-size` on `.claude-button`. Everything else scales with it.
- The button does not use your `Button` slot or your `classNames`. A broad rule in your own CSS,
  such as one for every `button`, can still reach it: make it skip `.claude-button`.
- **Words**: the default is "Continue with Claude" in English and in Spanish. If you override
  `oauth.claude`, use one of the phrases Anthropic approves: "Sign in with Claude", "Sign up with
  Claude", "Continue with Claude", "Log in with Claude", "Link your Claude account" or "Link your
  Claude identity". Its list has no translations.

If you do not use `@vitral-dev/auth-ui`, copy the HTML and CSS from Anthropic's
[buttons page](https://platform.claude.com/docs/en/manage-claude/oauth-apps/buttons).

## 5. Test and publish

A new app is in **testing**: only its test users can sign in. The person who created it is already
one, and you can add others on **Settings**. The list holds up to 10 people. Anyone else gets
`access_denied`.

To open it to every Claude user, click **Submit for review** on the app's page:

- The homepage must be on a domain of your own. Anthropic asks for a DNS TXT record to prove it, and
  a DNS change can take up to 48 hours. A shared domain of a hosting service does not count.
- The homepage's hostname must not contain or imitate `claude` or `anthropic`.
- Submit from the organization's default workspace. The Console cannot do it from another one. If
  the default workspace is in the EU, the Console cannot submit the app at all: contact
  [Anthropic support](https://support.claude.com/en/articles/9015913-how-to-get-support) to publish.
- Register every redirect URI first. On a live app, a new name, logo or homepage starts another
  review, and so can a redirect URI on another domain. A new homepage hostname limits sign-in to the
  test users until Anthropic approves it.
- A redirect URI that you add after the app is live must be on a domain you have proven, except a
  local one (`localhost`, `127.0.0.1` or `[::1]`).

An app limited to the members of your own organization (**Who can link**) needs no review.

## 6. Legal duties of the app owner

This is a summary to help you plan, not legal advice. Read the
[Linked Identity Terms](https://www.anthropic.com/legal/linked-identity-terms) (effective December
14, 2026).

- **Privacy policy and terms before the account.** Have a privacy policy that covers the sign-in
  data, and show it with your own terms before an account is created. Vitral creates the account
  inside the callback, so there is no later step: put both links next to the button.
- **Use.** Use the data to sign the person in and to create and maintain their account, or as they
  agreed.
- **Deletion.** Delete it within 30 days after the account is closed, or when the person asks. See
  [the next section](#7-delete-a-persons-sign-in-data).
- **Another way in.** Offer one, in case Claude stops being available to a person. `otp` or `magic`
  work with the same verified email and need no password.
- **No endorsement.** Do not suggest that Anthropic endorses your app.

## 7. Delete a person's sign-in data

The engine has no route that deletes a user, so this is a manual procedure. The data from a Claude
sign-in is the `sub`, the email and the name. It lives in:

| Where | What |
|---|---|
| `auth_accounts` | The Claude `sub`, next to your `user_id` |
| `auth_verified_emails` | The email |
| `auth_mfa_challenges` | `profile` has the email and the name while a second factor is pending |
| `auth_challenges` | The email of a sign-in or recovery that was started by email |
| `jobs` | The email, in the arguments of `sendEmail`. `done` and `failed` jobs are deleted after `VITRAL_JOB_RETENTION_DAYS` (7 by default) |
| `function_logs` | Whatever `createUser`, `sendEmail` and your other functions log, and the text of their errors. Deleted after `VITRAL_LOG_RETENTION_HOURS` (7 days by default) |
| `auth_rate_limits` | The SHA-256 of the email, even of an unverified one that was rejected, or the `user_id`. An hourly sweep deletes it once it is more than an hour old |
| Your tables and files | Whatever `createUser` and your app stored |
| Your email provider, other logs and backups | Outside the engine |

The name is put in the access token and is not stored in a table of users. `auth_audit` has the
`user_id` and the event, with no email and no `sub`, and is deleted after 90 days.

1. **Disable the user** with `POST /admin/auth/users/{userId}/disable`
   ([auth-admin.md](auth-admin.md)). It closes the open sessions, and nobody can sign in as that
   user while you work.
2. **Delete your own data** about the person with a mutation of your app: its user row, and anything
   else you hold.
3. **Delete the rows of the engine.** With `psql`, as the owner of the database:

   ```sql
   begin;
   delete from auth_challenges
    where user_id = 'USER_ID'
       or email in (select email from auth_verified_emails where user_id = 'USER_ID');
   delete from auth_mfa_challenges where user_id = 'USER_ID';
   delete from auth_passkey_challenges where user_id = 'USER_ID';
   delete from auth_refresh_tokens
    where session_id in (select id from auth_sessions where user_id = 'USER_ID');
   delete from auth_sessions where user_id = 'USER_ID';
   delete from auth_backup_codes where user_id = 'USER_ID';
   delete from auth_totp where user_id = 'USER_ID';
   delete from auth_passkeys where user_id = 'USER_ID';
   delete from auth_passwords where user_id = 'USER_ID';
   delete from auth_accounts where user_id = 'USER_ID';
   delete from auth_verified_emails where user_id = 'USER_ID';
   commit;
   ```

   This is the whole account, whatever the person signed in with. Take a
   [backup](backups.md) first and check the `user_id`: there is no undo.
4. **Decide about `auth_users`.** Its row holds only the `user_id` and the disabled date. If you
   delete it too, nothing about the user is left there.
5. Cover the copies: old jobs, `function_logs`, your email provider, other logs, and the retention
   of your backups.

If the person signs in with Claude again later, they are a new user: `createUser` runs again.

## 8. Limits to know

- **The `sub` belongs to one OAuth app.** Claude gives each app a different identifier for the same
  person. Keep one production app for the life of the product. If you replace it, no existing Claude
  link matches: a person whose email is verified is linked again by that email, and the others
  cannot get in with Claude. The same goes for an [import](auth-import.md): a Claude `sub` is valid
  only with the OAuth app that issued it.
- **The email may not be verified.** Claude marks it as verified only for some ways of signing in
  to Claude, so the same person can arrive with and without it. An unverified email never creates a
  user and never links to one: the answer is `email not verified`. A person whose Claude account is
  already linked still signs in, by the `sub` alone. That session's access token has no `email`
  until the first refresh, which adds the verified email the engine has stored for the user, not the
  address Claude sent.
- **An existing user cannot link from inside the app.** Linking happens at sign-in, by verified
  email. A user of yours whose Claude email is unverified, or is another address, cannot link it.
- **The email may be a relay address** from Apple (`privaterelay.appleid.com` or
  `private.icloud.com`), and messages to it might not arrive. Ask for a contact address if you need one.
- **Some people cannot approve any sign-in**, for example those who are only in Claude Enterprise
  organizations when one of them has verified their email domain. This is one more reason to offer
  another way in.
- **Google and GitHub do not change.** They have no `iss` check, and an unverified email is rejected
  there even when the account is linked.
