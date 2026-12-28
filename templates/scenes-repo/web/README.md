# Front end (`web/`)

A small [Vite](https://vite.dev), React and TypeScript app that talks to your Vitral engine. One screen
lists and adds notes with the functions of `scenes/hello.ts` (`listNotes`, `addNote`). The list is a live
query: it shows the new note when you add it, and when someone else does, with no polling. Replace the
screen and `src/api.ts` when you replace `scenes/hello.ts`.

| File | What |
|---|---|
| `src/client.ts` | Creates the `VitralClient` and, in development only, signs it in with a guest token |
| `src/api.ts` | The names, arguments and results of the functions the screen calls |
| `src/App.tsx` | The screen: `useQuery(api.listNotes, ...)` and `useMutation(api.addNote)` |
| `.env.example` | The three variables the app reads (`VITE_VITRAL_URL`, `VITE_VITRAL_TENANT_ID`, `VITE_VITRAL_DEV_TOKEN`) |
| `vendor/vitral-client/` | The client library (see below) |

## Run it against a local engine

The engine runs nothing for a connection that has no credential, and a browser connection can only use a
user's JWT, from a provider the engine knows (`auth.config.json`) and from an origin in its
`allowedOrigins`. For a local engine the Vitral repository has a script that makes both, and signs guest
tokens. It needs [Bun](https://bun.sh) and a clone of <https://github.com/vitral-dev/vitral>. **It is for a
local engine only**: never put the `auth.config.json` or the key it writes on a machine that is not yours.
Production sign-in is your auth provider's (see below).

1. Start a development engine as in [the skill](../.agents/skills/vitral-db/SKILL.md#the-local-loop), and
   push the scenes with `npx -y @vitral-dev/cli@0.1.0 dev` (or `deploy`). From the clone of the Vitral
   repository, write the development identity into this repository's `.vitral-dev/` (git ignores it):

   ```sh
   bun scripts/dev-identity.ts init --dir /path/to/your-repo/.vitral-dev
   ```

   It writes `.vitral-dev/dev-identity.json` (the private key, never mounted) and `.vitral-dev/scenes/auth.config.json` (the
   public key and the allowed origins `http://localhost:5173` and `http://127.0.0.1:5173`). It also writes
   `.vitral-dev/console.env`, a private file with a session secret: like the private key it is for this
   machine only and is never mounted. Mount that
   `scenes` folder in the engine container, read-only, as the skill's Login section says, and restart the
   engine: it reads `auth.config.json` only when it starts. (The example scene files `init` also copies there are
   ignored in push mode.)

2. Make the guest a member of the tenant. `scenes/hello.ts` uses `access: "member"`, which needs a row in
   `members`, and only a project-wide server key creates the first one. The key stays in your shell: it
   never goes into this app. A guest token's identity is `http://localhost/vitral-dev-guest|<sub>`; `--sub`
   keeps it the same between tokens. Key names are unique, so this one is called `web-dev`; if `VITRAL_KEY`
   already holds a project-wide key, skip the first line. Without Docker, run the engine binary instead:
   `DATABASE_URL=… <path-to-vitral-checkout>/target/release/vitral keys create web-dev` (the key is printed once, so capture it as shown).

   ```sh
   export VITRAL_KEY=$(docker exec vitral-engine vitral keys create web-dev)   # a project-wide key
   npx -y @vitral-dev/cli@0.1.0 run memberAdd \
     --args '{"tenantId":"acme","userId":"http://localhost/vitral-dev-guest|dev-user","role":"admin"}'
   ```

3. Mint a token for that identity and put it in `.env.local`, which git ignores:

   ```sh
   cp .env.example .env.local
   bun scripts/dev-identity.ts token --dir /path/to/your-repo/.vitral-dev --sub dev-user   # run in the Vitral clone
   ```

   Paste what it prints after `VITE_VITRAL_DEV_TOKEN=`. It lasts one hour (`--ttl` up to 86400 seconds):
   mint another when the page says the sign-in failed, and restart the dev server.

4. Install and start the app, then open <http://localhost:5173>:

   ```sh
   bun install      # or: npm install
   bun run dev      # or: npm run dev
   ```

   The port is fixed (`strictPort`): the engine refuses a browser from an origin that is not in
   `allowedOrigins`, so Vite stops instead of moving to another port. If you use another port, run `init`
   again with `--origin http://localhost:<port>` for each origin, and restart the engine.

`bun run typecheck` (or `npm run typecheck`) runs `tsc --noEmit`, and `bun run build` (or `npm run build`)
also builds `dist/`. A test in the Vitral repository runs both on this folder.

## Never put a server key or admin token in browser code

Everything in `src/`, and every `VITE_` variable, ends up in files the browser downloads, where anyone can
read it. So none of these is ever in `web/`: a server key (`vtk_...`), `VITRAL_ADMIN_TOKEN`, `VITRAL_KEY`,
`VITRAL_MASTER_KEY` or any other credential of the engine or of a service. The engine also refuses a server
key on a browser connection, but do not rely on that. Code that needs a server key (a server of yours, a job)
calls the engine over HTTP from the server (`VitralHttpClient` in the engine repository's `client/http.ts`;
it is not part of the copy here because it is server code).

`VITE_VITRAL_DEV_TOKEN` is the one exception, and only because a guest token is accepted by a local engine
alone (its issuer is `http://localhost/...`). `src/client.ts` reads it only when `import.meta.env.MODE` is
`"development"` (`npm run dev`), so `vite build` leaves it out of a production bundle.

## Sign real users in

The engine side is [the auth doc](https://github.com/vitral-dev/vitral/blob/main/docs/operations/auth-area.md)
(`auth.config.json` for an external provider, or native auth). In `src/client.ts`, give the client your
provider's JWT instead of the development token:

```ts
client.setAuth(async ({ forceRefresh } = { forceRefresh: false }) => getJwtFromYourProvider(forceRefresh));
```

**With native auth, prefer a front end that has a server.** This app is a static SPA: nothing of it runs on
a server, so it cannot keep a session in an HttpOnly cookie. If your front end has a server (Next.js, SvelteKit,
Remix, Hono, Express, Bun, …), use Vitral's
[HttpOnly cookie proxy](https://github.com/vitral-dev/vitral/blob/main/client/auth/README.md#apps-with-a-server-httponly-cookie-proxy):
a route on your server keeps the refresh token in a cookie that JavaScript cannot read. If you stay with a
static SPA, use
[direct mode](https://github.com/vitral-dev/vitral/blob/main/client/auth/README.md#static-spas-without-a-server-direct-mode):
the refresh token is then in `localStorage`, where an XSS or a compromised dependency can read it, so set a
strict CSP and keep third-party scripts off the page. Both are in `@vitral-dev/auth`, which is not on npm
either: [build its tarball](https://github.com/vitral-dev/vitral/blob/main/scripts/sdk/README.md) from the Vitral repository.

Add your production origin to `allowedOrigins`. A user also needs a row in `members` for the tenant (a
project key calls `memberAdd` for them, as above, or an admin of the tenant does).

## The client library is a copy

`@vitral-dev/client` is not on npm: in the Vitral repository it is a private package at version `0.0.0`
(only `@vitral-dev/cli` is published). So `vendor/vitral-client/` holds byte-for-byte copies of
`client/vitral.ts`, `client/react.tsx` and `client/LICENSE` from the engine you run. `VERSION` and `SOURCE`
there say which engine version and commit. The app imports `@vitral-dev/client` and
`@vitral-dev/client/react`, the names of the package, and `tsconfig.json` and `vite.config.ts` map them to
the copy. Do not edit the copy. A test in the Vitral repository fails when it differs from the engine repository's `client/vitral.ts` and `client/react.tsx`.

When the package is published, delete `vendor/` and the two aliases (`paths` in `tsconfig.json`, `alias` in
`vite.config.ts`), and add `@vitral-dev/client` to `dependencies`: no source file changes.

## Types

`src/api.ts` writes the types of the two functions by hand. After `deploy` or `codegen` has written
`generated/api.d.ts` (at the root of this repository), `makeApi<Api>()` with
`import type { Api } from "../../generated/api"` types the arguments of every function of `scenes/`. The
result of `listNotes` is `unknown` there (the scene declares no result type), so keep the `Note` type for it.
