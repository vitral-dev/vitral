# Running and self-hosting Vitral

## Running it locally

```bash
docker compose up -d postgres                       # Postgres 17 + pgvector on 127.0.0.1:54329
export DATABASE_URL=postgres://vitral:vitral@127.0.0.1:54329/vitral
cargo run                                           # serves scenes/ on ws://127.0.0.1:8787/
cargo test
cd client && bun test
```

`DATABASE_URL` is required; every other variable is optional (see
[Environment variables](configuration.md#environment-variables)). The engine creates its tables at start-up and
loads every top-level `*.ts` file in `SCENES_DIR` (default `./scenes`, `*.d.ts` excluded, in name
order; scene files do not `import` each other). The root `docker-compose.yml` only starts the
development Postgres. The engine image comes from the `Dockerfile`, and `deploy/docker-compose.yml`
starts a complete deployment (see [docs/operations/deployment.md](operations/deployment.md)).

A minimal scene:

```ts
// scenes/tasks.ts
query("listTasks", {
  args: { tenantId: v.string() },
  access: "member", // the engine checks it before the handler; see docs/operations/access.md
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId); // optional here: defence in depth
    return await ctx.db.query("tasks").where({ tenantId: args.tenantId }).list();
  },
});

mutation("addTask", {
  args: { tenantId: v.string(), title: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("tasks", { id, tenantId: args.tenantId, title: args.title, createdAt: ctx.now() });
    return { id };
  },
});
```

Every public `query`, `mutation` and `httpAction` declares `access` (`"member"`, `{ role: ["admin"] }`,
`"self"`, `"user"`, `"server"`, `"project"`, `{ public: "reason" }` or `{ custom: "reason" }`). With
`VITRAL_ACCESS=enforce` a function without it stops the engine from starting; the default, `warn`,
logs a warning and the function runs as before. A public `action` cannot be called from outside, so
it is written as `internalAction`. All the scenes of a deployment share one global scope (no
`import`), so each file prefixes its top-level names (see [A single namespace](operations/access.md#a-single-namespace)).


## Without Rust: the engine in Docker

`docker-compose.dev.yml` builds the engine from the `Dockerfile` and starts it with its own Postgres
(project `vitral-dev`, apart from the test Postgres above). Every port is bound to `127.0.0.1`.
There is no published image yet: the first `--build` compiles the engine inside Docker.

```bash
bun scripts/dev-identity.ts init                    # .vitral-dev/: dev key, auth.config.json, example scene, console.env
# Run init first, as your user, so Docker does not create .vitral-dev/ as root.
export VITRAL_ADMIN_TOKEN=$(openssl rand -hex 24)   # the console's sign-in token
docker compose -f docker-compose.dev.yml up -d --build
curl -fsS http://127.0.0.1:8787/health              # 200 once the engine has its database
# Console: http://127.0.0.1:8790  — paste VITRAL_ADMIN_TOKEN
TOKEN=$(bun scripts/dev-identity.ts token)          # guest JWT, 1 hour, for ws://127.0.0.1:8787
```

| Variable | Default | What |
|---|---|---|
| `VITRAL_DEV_PORT` | `8787` | Engine port on 127.0.0.1 |
| `VITRAL_DEV_PG_PORT` | `54330` | Postgres port on 127.0.0.1 (`vitral`/`vitral`) |
| `VITRAL_DEV_SCENES_DIR` | `./.vitral-dev/scenes` | Scenes and `auth.config.json`, mounted read-only |
| `VITRAL_ADMIN_TOKEN`, `VITRAL_MASTER_KEY` | unset | As in [configuration](configuration.md#environment-variables) |
| `VITRAL_DATA_BROWSER_WRITES` | `1` | The console's data browser may edit documents; `0` for read-only |
| `VITRAL_DEV_CONSOLE_PORT` | `8790` | Console port on 127.0.0.1 |

The stack also runs the console (`ui/console-core`) on `http://127.0.0.1:8790`: sign in with
`VITRAL_ADMIN_TOKEN`. Its session secret is `.vitral-dev/console.env`, written by `init` (Docker
Compose 2.24 or later). See `ui/console-core/README.md`.

After changing a scene or `auth.config.json`: `docker compose -f docker-compose.dev.yml restart vitral`.
`down -v` deletes the dev data.

**Development identity** (`scripts/dev-identity.ts`). `init` creates an ES256 key pair, keeps the private key in
`.vitral-dev/dev-identity.json` (mode 0600, gitignored, never mounted), writes `.vitral-dev/console.env` (the console session secret, kept on a second `init`), and writes the public key into
`.vitral-dev/scenes/auth.config.json` as `jwksJson`, with issuer `http://localhost/vitral-dev-guest`,
`applicationID` `vitral-dev` and `allowedOrigins` `http://localhost:5173` and `http://127.0.0.1:5173`
(`--origin` to change them; only local origins). `token` signs a guest JWT for a random `sub`
(`--sub` to keep one, `--ttl` up to 24 h). The engine verifies it like any provider's token; the
engine is unchanged. It also copies `templates/dev/scenes/notes.ts`, whose functions use
`access: "user"`, so a guest can call them without a `members` row. This is for a local engine only:
never put that `auth.config.json` or key in a deployment that is not on your machine.

## Operations guides

- [docs/operations/deployment.md](operations/deployment.md): the image and Docker Compose.
- [docs/operations/env.md](operations/env.md): scene environment variables (`process.env`,
  `VITRAL_ENV_*` and `vitral env`).
- [docs/operations/logs.md](operations/logs.md): function logs (`console.*`, `vitral logs`,
  `GET /admin/logs`).
- [docs/operations/files.md](operations/files.md): files on disk or in an R2 bucket
  (`VITRAL_FILES_S3_*`).
- [docs/operations/backups.md](operations/backups.md): scheduled backups of the database
  and files, verification and restore (`vitral backup`).
- [docs/operations/limits.md](operations/limits.md): per-tenant limits (429 with
  `Retry-After`; on by default).
- [docs/operations/alerts.md](operations/alerts.md): alerts (webhook, email, log; off by
  default).
- [docs/operations/sql-read.md](operations/sql-read.md): read-only SQL access for BI
  tools (`vitral sql readers`).
- [docs/operations/access.md](operations/access.md): the `access` declaration on public
  functions and `VITRAL_ACCESS`.
- [docs/operations/members.md](operations/members.md): tenant members and roles
  (`scenes/members.ts`).
- [docs/operations/admin.md](operations/admin.md): the `/admin/*` routes.
- [docs/operations/idempotency.md](operations/idempotency.md): idempotency keys on mutations.
- [docs/operations/effects.md](operations/effects.md): the recorded steps of actions and their
  retention.
