# Deployment

A deployment is one engine container, one database on a Postgres 17 server with pgvector, and its
scenes. Run a single replica per deployment: the subscription index and the `LISTEN` live in the
process.

## The image

The `Dockerfile` at the repo root builds the release binary on `rust:1.97-bookworm` and copies it
into `debian:bookworm-slim` together with the Postgres 17 client (for `vitral backup`), `curl` (for
the healthcheck) and `tini`. Only `Cargo.toml`, `Cargo.lock`, `schema.sql` and `src/` go into the
build.

- Runs as the `vitral` user (uid 10001), not root.
- Port `8787` (HTTP and WebSocket). `GET /health` answers 200 when the database responds and 503
  without it or while shutting down. The image's `HEALTHCHECK` polls it every 10 s with a 120 s
  start period.
- Data in `/data/files` (`FILE_ROOT`) and `/data/backups` (`VITRAL_BACKUP_DIR`), each on its own
  volume (the image does not declare `VOLUME`: Compose or your container platform defines them). A
  named volume inherits the image's ownership. A host directory bind-mounted on top must belong to
  uid 10001 (`chown -R 10001:10001 <dir>`), or the engine cannot write.
- `SCENES_DIR=/app/scenes`. The image ships without scenes.
- `PORT=8787`, `VITRAL_PG_DUMP` and `VITRAL_PG_RESTORE` point at the Postgres 17 binaries.
- The `ENTRYPOINT` is `tini` + the binary: with no arguments it serves; with arguments it runs the
  CLI (`keys`, `env`, `backup`, `logs`, `migrate`, `export`, `import`, `codegen`). `tini` forwards
  SIGTERM so the engine shuts down in order (`VITRAL_SHUTDOWN_SECS`).
- `CARGO_BUILD_JOBS` is a `Dockerfile` build argument (2 by default): the number of cargo/rustc
  jobs. On a machine of your own, raise it with `--build-arg CARGO_BUILD_JOBS=8`.

```bash
docker build -t vitral .
docker run --rm vitral env keygen
docker run --rm -e DATABASE_URL=... vitral keys create ci
```

You do not have to build it: each release is also published, signed, as
`ghcr.io/vitral-dev/vitral` (linux/amd64). Pin it by digest and verify the signature as described in
[Run the published image](../self-host.md#run-the-published-image).

## Scenes: mount them or bake them in

- **Mount** (a single server, testing): a read-only volume on `/app/scenes`, as
  `deploy/docker-compose.yml` does. `SCENES_HOST_DIR` is resolved relative to the `deploy/` folder
  (default `../scenes`).
- **Bake in**: the app's repo has its own `Dockerfile` on top of the engine image (in the example, the
  `vitral` image built in "The image", or the published image pinned by its digest). Each version of
  the app is then an image, and rolling back is changing the tag.

```dockerfile
FROM vitral
COPY --chown=vitral:vitral scenes/ /app/scenes/
```

```dockerfile
# Or on top of the published image, pinned by digest (verify it first, see docs/self-host.md):
FROM ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151
COPY --chown=vitral:vitral scenes/ /app/scenes/
```

The engine loads every top-level `*.ts` file in the scenes directory (except `*.d.ts`), in name
order; there are no `import`s between scene files. `auth.config.json` and `limits.json` go in the
same directory.

## A single server with Docker Compose

```bash
cp deploy/.env.example deploy/.env   # POSTGRES_PASSWORD, CONSOLE_SESSION_SECRET and, if you use encrypted env vars, VITRAL_MASTER_KEY
docker compose -f deploy/docker-compose.yml --env-file deploy/.env up -d --build
```

This builds the image from the root `Dockerfile` (to use the published image instead, set
`VITRAL_IMAGE=ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151` and start with `--no-build`; see
[Run the published image](../self-host.md#run-the-published-image)) and starts Postgres 17 with pgvector
(`max_connections=300`) and the engine with the scenes from `./scenes`, publishing port 8787 on
`127.0.0.1` only: put a TLS proxy in front (tokens and keys travel over it). On first database
init, Postgres runs `deploy/postgres/00-app-role.sh` (creates the non-superuser `vitral_app` role the
engine uses, and the `vector` extension) and `deploy/postgres/harden.sql` (the same script as
`vitral sql harden --print`) so a SQL reader cannot take the engine's advisory locks or create large
objects. An existing volume is not re-initialized: run harden once as the Postgres superuser
(`docker compose … exec postgres psql -U vitral -d vitral -v ON_ERROR_STOP=1 -f /docker-entrypoint-initdb.d/01-harden.sql`)
and create `vitral_app` if it is missing (see `deploy/postgres/00-app-role.sh`). The engine's
`DATABASE_URL` uses `vitral_app`, not the `vitral` superuser. Production Compose sets
`VITRAL_ACCESS=enforce`. The `.env` file sets
`POSTGRES_PASSWORD` (required), `CONSOLE_SESSION_SECRET` (required), `VITRAL_MASTER_KEY`, `VITRAL_ADMIN_TOKEN`, `VITRAL_METRICS_TOKEN`,
`VITRAL_BACKUP_CRON` (default `0 3 * * *`, a daily backup to the `backups` volume) and the
`VITRAL_FILES_S3_*` variables. The root `docker-compose.yml` is still only the Postgres for
development and tests.

The same file runs the console (`ui/console-core/Dockerfile`, built from `ui/` with Bun only; it
does not rebuild the engine) on `127.0.0.1:8790`. You sign in with `VITRAL_ADMIN_TOKEN` and get the
data browser. `deploy/.env` must set `CONSOLE_SESSION_SECRET` (`openssl rand -hex 32`; it seals the
session cookie): without it Compose refuses every command, so an existing deployment adds it before
the next `up`. Put a TLS proxy in front of the console as well: the admin token is pasted there and
the session cookie is `Secure`. Set `CONSOLE_TRUSTED_PROXIES` and `CONSOLE_TRUSTED_PROXY_HEADER`
so the sign-in limiter sees each client instead of the proxy (see `ui/console-core/README.md`,
"Behind a TLS proxy"). The console shows a few outbound links to Vitral Cloud; set
`VITRAL_CONSOLE_CLOUD_UPSELL=0` in `deploy/.env` to hide them. The engine gets
`VITRAL_DATA_BROWSER_WRITES=1`, so the data browser can edit documents (audited, protected tables
stay read-only); set it to `0` in `deploy/.env` for read-only.

To run CLI commands against that deployment:

```bash
docker compose -f deploy/docker-compose.yml --env-file deploy/.env exec vitral vitral keys create ci
```

To upgrade, update the checkout and run the same `up -d --build` command: Compose stops the old
container and then starts the new one, which is the order "Updates" below requires. With the
published image, upgrading means: check out the release tag (so `deploy/` and `ui/` match the image),
set `VITRAL_IMAGE` to the new release's digest, run
`docker compose -f deploy/docker-compose.yml --env-file deploy/.env build console`, then the same
command with `up -d --no-build`.

## Your own Postgres and container platform

The same deployment without Compose, on any platform that runs containers: a Postgres 17 server
with pgvector, one database and one role per deployment, and one container per deployment.

1. **Postgres.** A server with the `pgvector/pgvector:pg17` image and `max_connections` sized for
   the deployments that share it. With the default settings each engine process opens up to 54
   connections (48 in the four main pools plus 6 for background work; 55 with `VITRAL_ALERTS=1`);
   see "Database" in [configuration.md](../configuration.md#database-pools-and-timeouts).
2. **Database and role of the deployment.** As superuser:
   ```sql
   -- Once per server: nobody connects to the maintenance databases by default.
   REVOKE CONNECT ON DATABASE postgres FROM PUBLIC;
   REVOKE CONNECT ON DATABASE template1 FROM PUBLIC;  -- an open session there makes CREATE DATABASE fail

   -- Per deployment.
   CREATE ROLE app1 LOGIN PASSWORD '...' CONNECTION LIMIT 120;
   CREATE DATABASE app1 OWNER app1;
   REVOKE ALL ON DATABASE app1 FROM PUBLIC;
   \c app1
   CREATE EXTENSION IF NOT EXISTS vector;
   ```
   Without the `REVOKE`s any role can connect to another deployment's database (`CONNECT` is granted
   to `PUBLIC` by default).
   The engine creates its tables at start-up. The superuser creates the extension because the
   deployment role cannot. `CONNECTION LIMIT` covers two processes at once, for the version switch
   in step 3. The password goes inside `DATABASE_URL`: characters such as `@`, `/` or `:` must be
   percent-encoded in the URL.
3. **The app.** A container built from the app's repo (with the `Dockerfile` from "Scenes" above)
   or started from an already built image.
   - Exposed port `8787`, healthcheck `GET /health`.
   - Two persistent volumes: `/data/files` and `/data/backups` (backups on a different volume from
     files). `vitral backup restore` replaces the contents of `/data/files` in place, so that path
     can be the volume's mount point (see [backups.md](backups.md)). With R2 for files and S3
     for backups, the files volume only holds in-progress uploads.
   - One replica. Stop timeout of at least `VITRAL_SHUTDOWN_SECS` + 5 s.
   - **Updates:** by default stop the old container, then start the new one (turn off zero-downtime
     updates on the platform), with a few seconds of downtime. This is mandatory when the scenes
     change indexes (`index`, `searchIndex` or `vectorIndex`): an old engine does not maintain an
     index it does not know, and the new one deletes indexes it no longer declares (see
     `src/indexes.rs`). Only when the scenes do not change indexes can the platform
     start the new container before stopping the old one; during that window a subscription may
     miss or repeat a notification.
   - **Slow start-up:** the port opens once index preparation and search backfill finish. On a large
     database with new indexes that can exceed the image's 120 s `start-period`; raise it in the
     platform's healthcheck before deploying such a change.
4. **Deployment variables.**
   - `DATABASE_URL=postgres://app1:...@<postgres>:5432/app1`
   - `VITRAL_MASTER_KEY` if you use `vitral env set` (store it apart from the backups).
   - `VITRAL_FILES_S3_BUCKET`, `VITRAL_FILES_S3_ENDPOINT`, `VITRAL_FILES_S3_PREFIX=app1/files/`
     and the R2 credentials (see [files.md](files.md)).
   - `VITRAL_BACKUP_CRON` and `VITRAL_BACKUP_S3_*` with one prefix per deployment (see
     [backups.md](backups.md)).
   - `VITRAL_ALERTS=1` and the alert webhook or email (see [alerts.md](alerts.md)).
5. **Domain.** One subdomain per deployment behind the platform's TLS proxy, with WebSocket allowed.
   The process binds `VITRAL_BIND` (default `127.0.0.1`; the image and the Compose files set `0.0.0.0` so the published port is reachable) and the TCP peer is that proxy. Auth rate limits do not read
   `X-Forwarded-For` unless both `VITRAL_TRUSTED_PROXIES` and `VITRAL_TRUSTED_PROXY_HEADER` are
   set (see [configuration.md](../configuration.md) and [auth-area.md](auth-area.md)). Without
   them, every user behind the proxy shares one IP bucket.

Decommissioning a deployment means deleting its container, its database, its role and its R2 folder.

## Not there yet

- Rotating `VITRAL_MASTER_KEY` without downtime.
