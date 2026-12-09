# @vitral-dev/console

The self-host console for one Vitral deployment. It is a small server plus a React UI: you sign in with the engine's admin token and get a data browser over your documents, a view of your function logs, the scenes' environment variables, the deployment's keys, its read-only SQL logins, and the engine's metrics. The same package is meant to be imported by other hosts (such as the managed Vitral console), which add their own modules through the registry.

Today it ships six screens: the data browser (read and write, the home page), logs (read-only), env vars, keys, SQL readers, and metrics (read-only). Schema, functions, auth admin, and local backups are reserved capability ids and land in later releases.

License: AGPL-3.0-only (see the repository's `LICENSE`). The package is private and not published.

## How it signs in

The admin token never reaches the browser after you paste it.

1. You paste `VITRAL_ADMIN_TOKEN` on `/login`. The browser sends it once to the console server (`POST /api/session`).
2. The console server checks it against the engine from the server side (`GET /admin/data/tables`, no browser headers).
3. On success it sets an `HttpOnly`, `SameSite=Strict`, `Path=/` cookie (`Secure` and `__Host-` in production). The cookie is the token sealed with AES-256-GCM under a key derived from `CONSOLE_SESSION_SECRET`. Page JavaScript cannot read it, and the token is not in any response body or HTML.
4. The data browser, the logs page, the env vars page, the keys page, and the SQL readers page call same-origin paths (`/api/engine/admin/data/...`, `/api/engine/admin/logs`, `/api/engine/admin/env`, `/api/engine/admin/keys`, `/api/engine/admin/admin-keys`, `/api/engine/admin/sql-readers`). The console server forwards an allowlist of engine routes (`OSS_ENGINE_ROUTES`) with `Authorization: Bearer <token>`. The metrics page calls `/api/engine/metrics`, which the server forwards with its own `VITRAL_METRICS_TOKEN` instead (see "Metrics"). Everything else under `/api/engine` is 404 and never reaches the engine.

The engine keeps refusing browser requests to `/admin/*`; the browser never calls it. Every `/api/*` request must carry the `X-Vitral-Console: 1` header and must not be a cross-site fetch. Sign-out clears the cookie and ends that session in the running process. Sessions last 8 hours by default. A rotated admin token ends every session on the next engine call, and a new `CONSOLE_SESSION_SECRET` ends them all at once. Failed sign-ins are limited per client address (10 per 5 minutes). The address is the TCP peer, unless the peer is a proxy listed in `CONSOLE_TRUSTED_PROXIES` (see "Behind a TLS proxy").

## Logs

`/logs` shows the lines functions write with `console.*`, and the error line of a failed call, as the engine stores them (see `docs/operations/logs.md` at the repository root). It is read-only. Each line shows its time (UTC), level, function, kind, tenant, call id (`execId`, shared by every line of one call), whether the call succeeded, and the full message. Messages are shown as stored, wrapped but never cut, so the engine's `[redacted]` masks stay visible.

- **Filters**: function, tenant, level (a level includes the more severe ones), since (`30s`, `30m`, `2h`, `7d`, or an RFC 3339 time), and limit (default 100; the engine keeps it between 1 and 5000). They live in the page URL (`/logs?function=charge&level=warn`), so a view can be shared and survives a reload. A filter the engine rejects shows the engine's message as it returned it.
- **Newer lines**: the page shows the last `limit` matching lines. *Newer lines* asks for the lines after the last one on screen (`after=<id>`, the engine's own cursor, also kept in the URL); *Latest* goes back.
- **Live**: follows new lines (`follow=1`, NDJSON) and appends them as they arrive. The engine shows a line about 2 seconds after it is written. Turning Live off, changing a filter, or leaving the page closes the stream. The page keeps the latest 5000 lines while following.

The console server relays the follow as a stream: it is not buffered, the 30-second engine timeout covers only the wait for the engine's first answer, and the engine request ends when the browser disconnects. `src/host/main.ts` lifts Bun's idle timeout for that one request, because a quiet follow can send nothing for longer than that. Behind a reverse proxy, also make sure it does not buffer or time out long responses on `/api/engine/admin/logs`; the console sends `X-Accel-Buffering: no` on the follow.

## Env vars

`/env` manages the variables scenes read with `process.env` (see `docs/operations/env.md` at the repository root). It uses the engine's `/admin/env` routes through the console proxy, with the admin token from the session.

- **List without values**: each variable shows its name, source, and last update (UTC). The list never carries values, and the page does not fetch them up front.
- **Reveal**: *Reveal* reads one value (`GET /admin/env/{name}`) and shows it exactly, spaces and line breaks included; *Hide* drops it. A value lives only in the page's memory: never in the URL, `localStorage`, or `sessionStorage`. Refresh, a save, or a removal of that variable hides it again.
- **Set**: *Save to table* writes a value to the engine's encrypted table (`PUT`). It creates the variable, replaces its table value, or overrides a container variable with the same name. *Edit* and *Override* fill in the name; the value is typed fresh.
- **Remove from table**: deletes the table row (`DELETE`), after a confirmation. If a container variable has the same name, scenes see that value again. A container-only variable has no Remove: change it in the container's settings (`VITRAL_ENV_<NAME>`).
- **Sources**: `container` (from `VITRAL_ENV_*`), `table` (set here or with `vitral env set`), and `table (overrides container)` (the table value wins).

A change applies without restarting the engine, and every live subscription runs again. Engine errors are shown as the engine returned them (for example `does not exist`, `it is not in the table`, or `saved; could not be applied on this replica`, which means the value was saved but this replica could not apply it yet). The console server relays these calls with `Cache-Control: no-store` and does not log request or response bodies.

## Keys

`/keys` lists, creates, and revokes the deployment's keys (see `docs/operations/admin.md` at the repository root). It uses the engine's `/admin/keys` and `/admin/admin-keys` routes through the console proxy, with the admin token from the session; only that token may call them. The page has two sections, because the two kinds of key are not interchangeable:

- **API keys** (`vtk_`) call `POST /api/query` and `POST /api/mutation` from your server. They never pass `/admin/data/*`. A key can be scoped to one tenant (it then passes `ctx.auth.requireMember` only there); without a tenant it is project-wide.
- **Data-browser keys** (`vak_`) call `/admin/data/*` and, with the `auth:admin` scope, `/admin/auth/*`. They never pass `/api/query` or `/api/mutation`, nor `/admin/env`, `/admin/logs`, or `/admin/keys`. Each has exactly one scope: `data:read`, `data:write`, or `auth:admin`.

Both sections work the same way:

- **Lists**: name, prefix, tenant or scope, creation time, last use (API keys), and status. Revoked keys stay in the list, marked, without a Revoke button. The lists never carry the key text.
- **Create**: the engine returns the key text once. The page shows it in its own panel with a Copy button and a warning that it will not be shown again. Dismiss, Refresh, another create, revoking that key, or leaving the page drops it. It is never put in a table row, the URL, `localStorage`, or `sessionStorage`, and the page logs nothing. If you lose a key, revoke it and create another.
- **Revoke**: asks for a confirmation, then revokes by id. Calls with that key fail from then on; it cannot be undone.

Engine errors are shown as the engine returned them (for example `invalid name`, `an active key with that name already exists`, or `does not exist`). The console server relays these calls with `Cache-Control: no-store` and does not log request or response bodies.

## SQL readers

`/sql-readers` manages read-only Postgres logins for reporting tools such as Metabase or Looker (see `docs/operations/sql-read.md` at the repository root). A reader only has `SELECT` on the `vitral_read` views and cannot write Vitral data; writes still go through mutations. The page uses the engine's `/admin/sql-readers` routes through the console proxy, with the admin token from the session; only that token may call them.

- **List**: role (`<database>_<name>`), tenants (all, or a list), allowed IPs, creation time, and status (*Active*, *Login disabled*, or *Role missing* after a restore on another server). The list never carries a password. The data browser's own role is not listed.
- **Create**: name (1 to 32 of `[a-z0-9_]`, starting with a letter; `vitral_browser` is reserved), optional tenants (without them the reader sees every tenant, `members` included), optional allowed IPs (up to 32; `1.2.3.4` counts as `/32`), and connections (1 to 100, default 5). The engine returns the password once. The page shows it in its own panel with the user, database, and schema, a Copy button, and a warning that it will not be shown again. Host and port are those of your Postgres server; the engine does not return them. Dismiss, Refresh, another create, revoking that reader, or leaving the page drops the password. It is never put in a table row, the URL, `localStorage`, or `sessionStorage`, and the page logs nothing. To change the password or the tenants, revoke the reader and create it again.
- **Allowed IPs**: *Edit IPs* replaces the reader's list (`PUT …/allowed-ips`); an empty list clears it. The password does not change. The engine stores this list. If you use `vitral sql-door`, it only admits a reader from the networks in its list, and an empty list admits none. On a self-hosted install, a direct Postgres connection is decided by `pg_hba.conf`, not by this list.
- **Revoke**: asks for a confirmation, then revokes the role (the engine accepts the role name or the short name). The reader's privileges are removed, the role is dropped, and its sessions are closed.
- **Hardening**: when the engine reports `hardening.status` as `pending`, the page shows a warning with what is missing. Creating a reader can then fail with `409` until a Postgres superuser runs `vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d "$DATABASE"`; when the engine's role is not a superuser, the superuser must also run it on `template1`. Existing readers stay up. On the self-host Compose install the first Postgres init already does this.

Engine errors are shown as the engine returned them (for example `invalid reader name: …`, `role … already exists; …`, or `there is no reader …`). The console server relays these calls with `Cache-Control: no-store` and does not log request or response bodies.

## Metrics

`/metrics` is a read-only view of the engine's `GET /metrics` snapshot (see `docs/operations/alerts.md`, "Status", at the repository root): the job queue, CPU pressure, limits, firing alerts, the busiest tenants, counters, and p50/p90/p99 latency per histogram. *Refresh* reads it again; *Auto-refresh* (off by default) reads it every 15 seconds while the tab is visible. The numbers are per engine process and count from its start. Tenant labels are shown as the engine returns them: `(no tenant)` counts calls without a tenant, and `(otros)` groups the tenants past the engine's tracking cap.

The engine does not accept the admin token on `/metrics`: it wants `VITRAL_METRICS_TOKEN`. So **the console needs the same `VITRAL_METRICS_TOKEN` as the engine** to show this screen. The console process reads it at startup and sends it as `Authorization: Bearer …` on `GET /metrics` only; every other route still gets the session's admin token, and `/metrics` never gets the admin token. A signed-in session is still required. The token is never sent to the browser, put in a cookie or a URL, or logged.

- Not set on the console, or shorter than 16 characters: the screen says metrics are not configured, and the engine is not called. The console still starts (a set but unusable value prints a warning, without the value).
- Not set on the engine (it answers 404), or a different value (401): the screen says so. Neither signs you out.
- `POST /metrics` (the engine's maintenance route that resets every metric to zero) is not allowed through the console: it is 405 and never reaches the engine.

With the Compose files, put `VITRAL_METRICS_TOKEN` (16+ characters, for example `openssl rand -hex 24`) in `deploy/.env` or your environment; both the engine and the console get it.

## Run it with Docker Compose

The dev compose file at the repository root starts Postgres, the engine, and this console. Every port is bound to `127.0.0.1`.

```sh
# From the repository root
bun scripts/dev-identity.ts init                  # also writes .vitral-dev/console.env (CONSOLE_SESSION_SECRET)
export VITRAL_ADMIN_TOKEN=$(openssl rand -hex 24) # what you paste on /login
docker compose -f docker-compose.dev.yml up -d --build
```

Open `http://127.0.0.1:8790` and paste the value of `VITRAL_ADMIN_TOKEN`. The console reads its session secret from `.vitral-dev/console.env` (Docker Compose 2.24 or later); put your own `CONSOLE_SESSION_SECRET=...` there to replace it. It does not use `CONSOLE_DEV=1`: inside the container it listens on `0.0.0.0`, where the public development secret is refused. The dev compose file turns on the data browser's Edit mode (`VITRAL_DATA_BROWSER_WRITES=1` on the engine; set `VITRAL_DATA_BROWSER_WRITES=0` for read-only). Protected tables such as `members` stay read-only. `VITRAL_DEV_CONSOLE_PORT` changes the published port.

For a self-hosted server, `deploy/docker-compose.yml` runs the same image next to the engine. Set `CONSOLE_SESSION_SECRET` in `deploy/.env` (`openssl rand -hex 32`); see `docs/operations/deployment.md`.

The image is `ui/console-core/Dockerfile`. Its build context is `ui/` (it needs `../data-browser`), so it does not touch the engine image or the root `.dockerignore`:

```sh
docker build -f ui/console-core/Dockerfile -t vitral-console ui
docker run --rm -p 127.0.0.1:8790:8790 -e CONSOLE_SESSION_SECRET=... -e VITRAL_URL=http://host.docker.internal:8787 vitral-console
```

It runs `bun src/host/main.ts` as the `bun` user on `0.0.0.0:8790`, with a healthcheck on `/healthz`.

### Timed smoke

`scripts/console-compose-smoke.sh [dev|deploy]` (from the repository root, with Docker) brings the stack up, waits for the engine's `/health` and the console's `/healthz` and `/login`, and prints the seconds to "compose up" and to "panel open". It fails on a timeout (`SMOKE_TIMEOUT_SECS`, default 1800, since the first build compiles the engine) or if `/login` or the UI bundle names a managed-only product. With `VITRAL_ADMIN_TOKEN` set it also signs in and lists tables. `SMOKE_BUILD=0` skips `--build`; `SMOKE_DOWN=1` stops the stack at the end. It is not part of CI; `test/host.test.ts` runs the same checks against a fake engine without Docker.

## Run it from source

You need [Bun](https://bun.sh) 1.4 (tested with 1.4.4) and an engine with an admin token (for example the dev compose stack above).

```sh
cd ui/console-core
bun install --frozen-lockfile
bun run dev            # builds dist/ and serves http://127.0.0.1:8790 with CONSOLE_DEV=1
```

If the compose console is running, stop it first (`docker compose -f docker-compose.dev.yml stop console`) or it holds port 8790. `CONSOLE_DEV=1` uses a public development secret, so it works only when `CONSOLE_HOST` is a loopback address (`127.0.0.1`, `::1`, or `localhost`); on any other address the console refuses to start.

For production, build once and run the server behind a TLS proxy:

```sh
bun install --frozen-lockfile
bun run build
CONSOLE_SESSION_SECRET=$(openssl rand -hex 32) VITRAL_URL=http://vitral:8787 CONSOLE_HOST=0.0.0.0 bun run start
```

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `VITRAL_URL` | `http://127.0.0.1:8787` | Engine base URL. Only the console server uses it. |
| `CONSOLE_SESSION_SECRET` | required | 32+ characters. Seals the session cookie. Changing it ends every session. |
| `CONSOLE_HOST` | `127.0.0.1` | Listen address. |
| `CONSOLE_PORT` | `8790` | Listen port. |
| `CONSOLE_SESSION_TTL_HOURS` | `8` | Session lifetime, 1 to 24 hours. |
| `CONSOLE_COOKIE_SECURE` | `true` | Set `false` only for plain-HTTP development. |
| `CONSOLE_DEV` | unset | `1` allows a public development secret (with a startup warning) and plain-HTTP cookies. Only on a loopback `CONSOLE_HOST`. Never in production. |
| `CONSOLE_TRUSTED_PROXIES` | unset | Comma-separated IPs or CIDRs of the proxies allowed to name the client. |
| `CONSOLE_TRUSTED_PROXY_HEADER` | unset | One header name, for example `X-Forwarded-For`. Read only when the TCP peer is in `CONSOLE_TRUSTED_PROXIES`. |
| `VITRAL_METRICS_TOKEN` | unset | The engine's metrics token (same value, 16+ characters). Optional: without it the Metrics screen says it is not configured. Sent only to the engine's `GET /metrics`. |
| `VITRAL_CONSOLE_CLOUD_UPSELL` | `1` | `0` hides the Vitral Cloud links (the sidebar's "Try Vitral Cloud" and "See plans", and the "Vitral Cloud" section). See "Vitral Cloud links". |

The public development secret is refused on a non-loopback `CONSOLE_HOST` (`0.0.0.0`, `::`, or any other address), whether it comes from `CONSOLE_DEV=1` or is set as `CONSOLE_SESSION_SECRET`: anyone who knows it could forge a session cookie.

### Behind a TLS proxy

The sign-in limiter keys on the client address. By default that is the TCP peer, and a forwarded header is ignored, so a client cannot pick its own bucket by sending `X-Forwarded-For`. Behind a proxy, every user then shares the proxy's bucket. To split them, set both variables (the same model as the engine's `VITRAL_TRUSTED_PROXIES` and `VITRAL_TRUSTED_PROXY_HEADER`):

- `CONSOLE_TRUSTED_PROXIES`: the proxy as the console sees it. With Compose and a proxy on the host, that is the gateway of the Compose network (for example `172.18.0.1`, or `172.16.0.0/12`).
- `CONSOLE_TRUSTED_PROXY_HEADER`: the header the proxy sets, usually `X-Forwarded-For`.

The header is read only when the TCP peer is in the list. The client is the rightmost address in it (repeated header lines count as one list), which is the hop the trusted proxy added; anything to its left came from the client and is not used. If that value is not an IP address, the peer is the key. A header without a proxy list, an entry that is not an IP or CIDR, or an invalid header name stops startup. A list without a header keeps the peer as the key and prints a warning.

The theme (dark by default, or light) is stored in a plain `vitral_console_theme` cookie that holds only the theme name.

### Vitral Cloud links

Some products exist only on Vitral Cloud, the hosted Vitral service. The self-host console shows where to find them: a "Try Vitral Cloud" button and a "See plans" link at the bottom of the sidebar, and a "Vitral Cloud" section (last in the navigation) with one card per product. They are plain links that open in a new tab. The console makes no request for them and sends nothing about the deployment; the only thing added to each URL is `utm_source=console&utm_medium=upgrade_link&utm_campaign=<link id>`, and `rel="noreferrer"` keeps the console's address out of the request. The destinations are fixed in `src/upsell/catalog.ts`.

They are on by default in the self-host console. Set `VITRAL_CONSOLE_CLOUD_UPSELL=0` (or `false`) to hide them. Another host that builds its own console does not show them unless it passes `upsell` to `ConsoleApp` (or `Shell`) and `ossModules({ upsell: true })`.

## Package entry points

| Entry | What it is |
|---|---|
| `./registry` | `createConsole`, `ConsoleModule`, `OSS_CAPABILITY_IDS`. Navigation and routes come from the registered modules. No React at runtime. |
| `./oss` | `ossModules()` and `createOssConsole()`: the modules this package registers (today, `data-browser`, `logs`, `env`, `keys`, `sql-readers`, then `metrics`; with `{ upsell: true }`, also the "Vitral Cloud" section). |
| `./shell` | `ConsoleApp`, `Shell`, `LoginPage`, theme helpers, and `ConsoleRuntimeContext` for a host's own session handling. Also the Vitral Cloud link components (`UpgradeToCloudLink`, `SeePlansLink`, `LockedFeatureCard`, `CloudUpsellPage`, `cloudUpsellModule`); `ConsoleApp` and `Shell` take `upsell` (default `false`). |
| `./pages/data-browser` | `DataBrowserPage`, `dataBrowserModule`, and the proxy adapters for `@vitral-dev/data-browser`. |
| `./pages/logs` | `LogsPage`, `logsModule`, and the logs client (`createLogsClient`). |
| `./pages/env` | `EnvPage`, `envModule`, and the env client (`createEnvClient`). |
| `./pages/keys` | `KeysPage`, `keysModule`, and the keys client (`createKeysClient`). |
| `./pages/sql-readers` | `SqlReadersPage`, `sqlReadersModule`, and the SQL readers client (`createSqlReadersClient`). |
| `./pages/metrics` | `MetricsPage`, `metricsModule`, and the metrics client (`createMetricsClient`). |
| `./i18n` | `ConsoleMessagesProvider`, `SectionMessages`, `useConsoleMessages`, `useConsoleLocale`, the English catalog (`en`), `mergeMessages`, the `format`/`rich`/`plural` helpers, and the types `ConsoleMessages`, `DeepPartial`, `ConsoleMessagesProviderProps`, `PluralMessage`, and one per section (`CommonMessages`, `CommonErrorMessages`, `ShellMessages`, `LoginMessages`, `LogsMessages`, `KeysMessages`, `EnvMessages`, `SqlReadersMessages`, `MetricsMessages`). See "Translating the console". |
| `./client` | Same-origin fetch helpers, the session client, the data browser adapters, the logs client, the env client, the keys client, the SQL readers client, and the metrics client. |
| `./server` | `createConsoleServer` (standard `Request`/`Response`, Web Crypto; `metricsToken` for the metrics route), session sealing, the engine route allowlist (`OSS_ENGINE_ROUTES`), config parsing, and the proxy helpers for a host's own proxy (see below). |
| `./styles.css` | Console theme tokens, Geist fonts, the data browser styles, and the shell. Global: for the self-host page. |
| `./embed.css` | The page styles and theme tokens, every rule under `.vc-embed`. No fonts, no globals. For pages embedded in another host. |

Every `./pages/*` entry also exports `ConsoleRuntimeContext`, `useConsoleRuntime`, and the `ConsoleRuntime`, `ModuleRenderContext`, and `NavigateOptions` types, so a host can render a page without the shell.

A host adds its own module with an `"<owner>:<name>"` id and leaves the registry unchanged:

```tsx
import { createConsole } from "@vitral-dev/console/registry";
import { ossModules } from "@vitral-dev/console/oss";
import { ConsoleApp } from "@vitral-dev/console/shell";

const console = createConsole({
  modules: [...ossModules(), { id: "acme:reports", title: "Reports", path: "/reports", render: () => <Reports /> }],
});

<ConsoleApp console={console} />;
```

The shell's self-host labels are props with defaults: `editionLabel` (sidebar footer, "Self-hosted"), `identityLabel` (the badge next to Sign out, "Operator"), and `identityTitle` (its tooltip, "Signed in with the admin token"). Pass them to `ConsoleApp` or `Shell` to show other labels without forking the shell:

```tsx
<ConsoleApp console={console} editionLabel="Acme edition" identityLabel={user.email} identityTitle={`Signed in as ${user.email}`} />
```

### Page options for a host

A host that mounts pages one by one can narrow them to one tenant, lock some values, or make a page read-only. These options only change the UI; the host's server must still enforce the same rules. Without them each page behaves as above.

| Page | Option | Effect |
|---|---|---|
| Logs | `fixedTenant?: string` | Every request asks for that tenant. The tenant filter and column are hidden, `tenant` is never written to the URL, and a note says lines are limited to that tenant (lines without a tenant are not shown). |
| Keys | `fixedTenant?: string` | The tenant field is hidden, every new API key is created with that tenant, and only that tenant's API keys are listed (filtered in the page). |
| Keys | `dataBrowserKeys?: boolean` | `false` hides the data-browser key section and never calls its endpoints. Default `true`. |
| Keys | `reservedNames?: (name) => string \| null` | A non-null reason makes that key's row read-only (no Revoke) and shows the reason; creating a key with that name is refused with the reason. |
| SQL readers | `fixedTenants?: string[]` | The tenants field is hidden and every reader is created with these tenants. |
| SQL readers | `readOnly?: boolean` | `true` lists readers only: no create form, no allowed-IPs editor, no Revoke, and those endpoints are never called. A note says readers are managed elsewhere. Default `false`. |
| Metrics | `tenant?: string` | Busiest tenants and Alerts show only that tenant; the other sections are labeled engine-wide. A note says when the engine does not report that tenant. |
| Env vars | `lockedNames?: (name) => string \| null` | A non-null reason makes that row read-only (no Reveal, Edit, or Remove) and shows the reason; saving a variable with that name is refused with the reason. |
| Env vars | `notice?: ReactNode` | A banner at the top of the page. |
| Env vars | `readOnly?: boolean` | `true` lists names and sources only: no Reveal, no set form, no Edit or Remove, and those endpoints are never called. A note says variables are managed elsewhere. Default `false`. |

```tsx
keysModule({ fixedTenant: "acme", dataBrowserKeys: false, reservedNames: (name) => (name === "host" ? "Managed by the host." : null) });
```

## Translating the console

The shell and the logs, env vars, keys, SQL readers, and metrics pages read their text from a message catalog. English is the default and is what the self-host console shows. A host translates the console by wrapping it in `ConsoleMessagesProvider` with any part of the catalog; whatever it leaves out stays English.

```tsx
import { ConsoleMessagesProvider, type ConsoleMessages, type DeepPartial } from "@vitral-dev/console/i18n";

const es: DeepPartial<ConsoleMessages> = {
  common: { refresh: "Actualizar", loading: "Cargando…" },
  shell: { signOut: "Cerrar sesión", moduleTitles: { logs: "Registros" } },
  logs: { title: "Registros", filters: { levelAndAbove: "{level} o más grave" } },
};

<ConsoleMessagesProvider messages={es} locale="es">
  <ConsoleApp console={console} />
</ConsoleMessagesProvider>;
```

- **Catalog**: `src/i18n/en.ts` holds every English string, in sections: `common` (shared buttons and engine error reasons), `shell` (navigation, sign-in, theme toggle, document title), `logs`, `keys`, `env`, `sqlReaders`, `metrics`, and `upsell` (the Vitral Cloud links; product names stay as written in `src/upsell/catalog.ts`). `ConsoleMessages` in `src/i18n/messages.ts` is its type.
- **Placeholders**: `{name}` is filled in by the console; keep it in the translation. Text between backticks is shown as code (a command, a path, an environment variable): keep those tokens as they are.
- **Counts**: messages that depend on a count have `one` and `other` forms.
- **Stable objects**: the provider merges its `messages` whenever the object changes. Define the catalog at module level or memoize it (`useMemo`) so it is not rebuilt on every render.
- **Locale**: `locale` sets how the metrics page formats numbers and the time of the last refresh. Without it, or with a tag `Intl` rejects, the formats are the ones shown today.
- **Navigation**: a module's navigation label and document title follow one rule, first match wins: `shell.moduleTitles[id]` (`{ logs: "Registros" }`); then the module's own `title` when it is not the built-in English one (a page's `messages.title`, or a host's module); then, for the logs, keys, env vars, SQL readers, and metrics pages, their section's `title` (`logs.title`); then the module's `title`.
- **One page**: each page's options take `messages` for that page's section only (`logsModule({ messages: { title: "Registros" } })`, or `ossModules({ logs: { messages } })`). They win over the provider for that page and also set the module's title.
- **Shell props**: `editionLabel`, `identityLabel`, and `identityTitle` on `ConsoleApp` or `Shell` still win over the catalog.

The data browser page has its own catalog: pass `messages` and `locale` in its options. A test (`test/i18n-literals.test.ts`) fails when the shell or one of these pages gains a hard-coded string in JSX: text children, string expressions rendered as children, and string literals in any attribute or component prop (`title`, `placeholder`, `text`, `empty`, `headers={[…]}`, …) except non-visible ones such as `className`, `key`, `href`, and `data-*`. Add the text to the catalog instead. It does not check text built in plain TypeScript outside JSX (error and notice functions, status and validation messages); review those by hand.

`src/host/main.ts` is the self-host entry (`Bun.serve`). It is not exported; another host mounts `createConsoleServer(...).fetch` or provides its own server. A host with an idle timeout passes `onStream` in the second argument of `fetch` and lifts the timeout there, as `main.ts` does for the log follow.

## Embedding pages in another host

A React host with its own layout, router, session, and design system can render single pages without the console shell, router, or global stylesheet.

**Styles.** Import `@vitral-dev/console/embed.css` (and, for the data browser page, `@vitral-dev/data-browser/styles.css`) instead of `styles.css`, and wrap the pages in a `.vc-embed` container. Every rule of `embed.css` is under `.vc-embed`: it sets no `:root`, `html`, `body`, or `*` rule and loads no font. The theme is the container's `data-theme` (`dark`, the default, or `light`). The host provides the semantic variables the data browser reads (`--background`, `--foreground`, `--primary`, `--border`, `--radius`, …); `embed.css` never sets them. The type uses `--font-sans` and `--font-mono` (Geist first, then system faces); set them on `.vc-embed` to use the host's faces. The container is a flex column: give it a height for the data browser page.

**Runtime and render context.** A page reads two things from its host: a `ConsoleRuntime` (what to do when an API call answers 401, and how to sign out) through `ConsoleRuntimeContext`, and a `ModuleRenderContext` prop (`pathname`, `search`, `navigate`) that ties its filters to the host's router.

```tsx
import "@vitral-dev/console/embed.css";
import { ConsoleRuntimeContext, LogsPage, type ConsoleRuntime, type ModuleRenderContext } from "@vitral-dev/console/pages/logs";

// `host` and `HostRouter` stand for the host's own session and router.

const runtime: ConsoleRuntime = {
  onUnauthorized: () => host.signIn(),
  signOut: () => host.signOut(),
};

export function HostLogs({ pathname, search, push, replace }: HostRouter) {
  const context: ModuleRenderContext = {
    pathname,
    search, // "" or "?…"
    navigate: (to, options) => (options?.replace ? replace(to) : push(to)),
  };
  return (
    <ConsoleRuntimeContext.Provider value={runtime}>
      <div className="vc-embed" data-theme="light">
        <LogsPage context={context} engineBase="/api/engine" />
      </div>
    </ConsoleRuntimeContext.Provider>
  );
}
```

`engineBase` is the host's same-origin proxy prefix (default `/api/engine`). Every call from the page carries the `x-vitral-console: 1` header (`CONSOLE_REQUEST_HEADER`).

**Proxy.** A host that does not mount `createConsoleServer` builds its own proxy from `@vitral-dev/console/server` with the same protections:

- `isSameOriginApiRequest(request)`: the console header is present and `Sec-Fetch-Site` is not cross-site.
- `matchEngineRoute(OSS_ENGINE_ROUTES, method, path)` and `routeQuery(route, url.searchParams)`: only allowlisted engine routes, only their documented query parameters.
- `readBody(request, route.maxBodyBytes ?? DEFAULT_MAX_BODY_BYTES)`: the body, or `null` when it is over the limit.
- `createEngineClient(...).call({ ..., stream: isStreamCall(route, query), signal })`: the engine call, with the browser's signal for a log follow.
- `relayEngineResponse(upstream, stream)`: only `content-type` and `retry-after` from the engine, `cache-control: no-store`, and the body passed on as a stream, so an NDJSON log follow reaches the browser line by line.
- `errorJson`, `json`, and `withSecurityHeaders` for the host's own answers.

The host decides which credential goes to the engine and what an engine 401 means for its session; `createConsoleServer` (`src/server/app.ts`) is the reference.

## Develop

```sh
bun install --frozen-lockfile
bun test              # server, config, client, registry, logs, env, keys, SQL readers, and metrics proxy, host proxy helpers, embed styles, frontier, brand, React, panel, and host-process tests
bun run typecheck     # strict TypeScript over this package
bun run build         # typecheck, then bundle the UI into dist/
bun run embed-css     # regenerate src/styles/embed.css after changing tokens.css, controls.css, or pages.css
```

`@vitral-dev/data-browser` comes from `../data-browser` (`file:` dependency). Bun copies it into `node_modules`, so run `bun install` again after changing that package.

The frontier test fails if this package's sources or docs name a managed-only product, or import anything outside React, the data browser, and Bun/Node built-ins. The one exception is `src/upsell/catalog.ts`, which lists the hosted-only products by name for the Vitral Cloud links; it imports nothing, and every other term stays forbidden there too.

## Brand

The colors and type come from the console's theme tokens (`src/styles/tokens.css`) and Geist (`src/assets/fonts`, SIL OFL 1.1; see `SOURCE.md` there). The logos in `src/assets/brand` are the official files, unchanged. `src/styles/globals.css` (imported by `console.css`) maps the data browser's semantic CSS variables (`--background`, `--foreground`, `--muted`, `--border`, `--ring`, `--card`, `--accent`, `--destructive`, `--input`) onto those tokens. "Vitral" and the logo are trademarks; the AGPL license does not grant rights to them.
