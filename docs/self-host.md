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
development Postgres. The engine image is published (see [Run the published image](#run-the-published-image))
or built from the `Dockerfile`, and `deploy/docker-compose.yml` starts a complete deployment (see
[docs/operations/deployment.md](operations/deployment.md)).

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

Every public `query`, `mutation`, `action` and `httpAction` declares `access` (`"member"`, `{ role: ["admin"] }`,
`"self"`, `"user"`, `"server"`, `"project"`, `{ public: "reason" }` or `{ custom: "reason" }`). With
`VITRAL_ACCESS=enforce` a function without it stops the engine from starting; the default, `warn`,
logs a warning and the function runs as before (a public `action` without it is never callable from a
client). An action only jobs and crons run is an `internalAction`. All the scenes of a deployment share one global scope (no
`import`), so each file prefixes its top-level names (see [A single namespace](operations/access.md#a-single-namespace)).


## Run the published image

Each release tag (`v0.1.0`) publishes the engine image to GitHub Container Registry as
`ghcr.io/vitral-dev/vitral`, tagged with the version (`0.1.0`, no leading `v`) and the short commit
(`sha-<short sha>`). There is no `latest` tag.

```bash
docker pull ghcr.io/vitral-dev/vitral:0.1.0
docker pull ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151   # the same image, pinned by its digest
```

A tag can be moved; a digest cannot. **In production, pin the digest.** The digest of each release is
in the summary of the "Publish image" workflow run for its tag, and `docker buildx imagetools inspect
ghcr.io/vitral-dev/vitral:0.1.0` prints it.

**Verify it before you run it.** The image is signed without a key: the signature comes from the
publish workflow's GitHub identity, so there is nothing to download or trust but that identity. You
need [cosign](https://docs.sigstore.dev/cosign/system_config/installation/) 3.x or later:

```bash
cosign verify ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151 \
  --certificate-identity-regexp '^https://github\.com/vitral-dev/vitral/\.github/workflows/publish-image\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

The build provenance, which says which commit and workflow built the image, is attested too. With the
[GitHub CLI](https://cli.github.com/) (`gh attestation verify` needs an authenticated `gh`: run
`gh auth login` first):

```bash
gh attestation verify oci://ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151 --repo vitral-dev/vitral \
  --signer-workflow vitral-dev/vitral/.github/workflows/publish-image.yml
```

The image is **linux/amd64 only** for now. On Apple Silicon and other arm64 hosts Docker runs it
under emulation, which may be slow or unreliable; building from source with the `Dockerfile`
(`docker build -t vitral .`) is recommended.

The image ships without scenes: mount your scenes directory read-only at `/app/scenes`. It needs a
Postgres 17 with pgvector (see [Your own Postgres](operations/deployment.md#your-own-postgres-and-container-platform)).
A minimal run, with the same variables as `deploy/docker-compose.yml`:

```bash
docker run -d --name vitral \
  -e DATABASE_URL=postgres://<user>:<password>@<host>:5432/<database> \
  -e VITRAL_ACCESS=enforce \
  -e VITRAL_ADMIN_TOKEN=<16 characters or more> \
  -p 127.0.0.1:8787:8787 \
  -v "$PWD/scenes:/app/scenes:ro" \
  -v vitral-files:/data/files \
  -v vitral-backups:/data/backups \
  ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151
curl -fsS http://127.0.0.1:8787/health
```

To run the complete deployment (Postgres, engine and console) with the published image, set
`VITRAL_IMAGE` for `deploy/docker-compose.yml` and start it without building. You can also put
`VITRAL_IMAGE` in `deploy/.env`. Your checkout (`deploy/`, `ui/`) should be at the same tag as the
image you deploy (`git checkout v0.1.0` for the image of release `0.1.0`), because the Compose file and
the console come from the checkout and the engine from the image:

```bash
cp deploy/.env.example deploy/.env   # and fill in the secrets
export VITRAL_IMAGE=ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151
docker compose -f deploy/docker-compose.yml --env-file deploy/.env build console   # Bun only, no Rust
docker compose -f deploy/docker-compose.yml --env-file deploy/.env up -d --no-build
```

`--no-build` makes Compose pull the engine image instead of building it. It applies to every
service, so the first command builds the console image (from `ui/`, with Bun only) beforehand; skip
it if you already built the console. Without `VITRAL_IMAGE`, the same file builds the engine from the
`Dockerfile`, as before. Do not run `scripts/console-compose-smoke.sh deploy` with `VITRAL_IMAGE` set
unless you also set `SMOKE_BUILD=0`: the script passes `--build` by default, which would build the
engine from source and tag your build with the name of the published image (and fail for a digest
reference).

## Without Rust: the engine in Docker

`docker-compose.dev.yml` builds the engine from the `Dockerfile` and starts it with its own Postgres
(project `vitral-dev`, apart from the test Postgres above). Every port is bound to `127.0.0.1`.
This stack always builds the engine from the `Dockerfile`, so the first `--build` compiles the engine
inside Docker. To use the published image instead, see [Run the published image](#run-the-published-image).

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
- [docs/operations/external-writes.md](operations/external-writes.md): live queries over rows
  written straight to Postgres (beta, off by default, only on a Postgres you run yourself).
