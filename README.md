<div align="center">
  <img src=".github/assets/hero.png" alt="Vitral — the open-source reactive backend on Postgres" width="100%" />

  <p><strong>The open-source reactive backend on Postgres.</strong></p>

  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-blue.svg" alt="License: AGPL-3.0" /></a>
    <a href=".github/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/vitral-dev/vitral/ci.yml?branch=main&label=CI" alt="CI" /></a>
    <a href="https://vitral.dev/discord?src=readme"><img src="https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white" alt="Discord" /></a>
    <a href="https://x.com/vitraldev"><img src="https://img.shields.io/badge/X-@vitraldev-000000?logo=x&logoColor=white" alt="X @vitraldev" /></a>
  </p>
</div>

<br />

## About

Vitral is the reactive backend on Postgres. Write TypeScript functions, get live queries.
The engine is a single Rust binary.
When the data changes, Vitral updates the screens of connected users in real time over WebSocket, without
Redis, queues or a hand-rolled pub/sub.

In a CRM or a chat, a new message appears for the whole team at once — no refresh, and no extra
infrastructure.

## Why Vitral

- Live queries on Postgres: screens update when the data they read changes
- Queries and mutations written in TypeScript
- No Redis or pub/sub to operate
- Your jobs and scripts can write straight to Postgres and connected apps update live (beta,
  opt-in, scene tables only: [docs/operations/external-writes.md](docs/operations/external-writes.md))
- A scheduler for delayed and recurring work
- Auth built in
- A self-host console: data browser, logs, env vars, API keys, SQL readers, and metrics
- Installable components, configured in `vitral.config.ts` (members ships in this repo)
- Self-hostable as a single Rust binary

## Quick start

You need Rust, Docker, and Bun (Bun is used for the developer CLI, the console, and the client tests).

```bash
docker compose up -d postgres                       # Postgres 17 + pgvector on 127.0.0.1:54329
export DATABASE_URL=postgres://vitral:vitral@127.0.0.1:54329/vitral
cargo run                                           # serves scenes/ on ws://127.0.0.1:8787/
cargo test
cd client && bun test
```

`DATABASE_URL` is required; every other variable is optional. `cargo run` binds `127.0.0.1` by default (`VITRAL_BIND`). More in
[docs/self-host.md](docs/self-host.md).

### `vitral dev`

For development, start the engine with `VITRAL_SCENES_SOURCE=push` and use the developer CLI in `cli/`
(`@vitral-dev/cli`, on npm) to bundle your scenes and push them on every save. Install it in your
project with `npm i -D @vitral-dev/cli`, or run it once with `npx -y @vitral-dev/cli dev`. Use the
scoped name: the unscoped `vitral` on npm is a different, third-party package, so never `npx vitral`.
A global install can shadow the engine binary of the same name; `./node_modules/.bin/vitral` is the
safe project-local command. To work on the CLI from this repository, build it as below.

```bash
export VITRAL_SCENES_SOURCE=push
export VITRAL_ADMIN_TOKEN=<the running engine's admin token>
cargo run
# in another terminal:
cd cli && bun install --frozen-lockfile && bun run build
./node_modules/.bin/vitral dev --url http://127.0.0.1:8787
```

`vitral deploy` pushes once; `vitral codegen` is a dry run that writes types without applying the
bundle. See [cli/README.md](cli/README.md). The same CLI inspects a running engine (`vitral status`,
`tables`, `data`, `functions`, `logs`, `env`) and serves those tools as an MCP server (`vitral mcp start`).

Without Rust on the host, `docker-compose.dev.yml` builds the engine from this repository and runs it
with its Postgres, on 127.0.0.1 only. There is no published engine image yet, so there is nothing to
`docker pull`; the first `--build` compiles it. See
[docs/self-host.md](docs/self-host.md#without-rust-the-engine-in-docker).

### Run the published image

Each release publishes a signed engine image (linux/amd64 only for now) to GitHub Container Registry
(verifying needs cosign 3.x or later):

```bash
docker pull ghcr.io/vitral-dev/vitral:0.1.0
docker pull ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151   # pin the digest in production
cosign verify ghcr.io/vitral-dev/vitral@sha256:9d85f29cb6f45bafe5c7e548a2db0a9bdbd2c467a661e3442b9163f8f7312151 \
  --certificate-identity-regexp '^https://github\.com/vitral-dev/vitral/\.github/workflows/publish-image\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Mount your scenes at `/app/scenes`. See [Run the published image](docs/self-host.md#run-the-published-image)
for `docker run`, Docker Compose and `gh attestation verify`.

## How it works

Your app subscribes to a query over WebSocket. Vitral runs that query against your Postgres.
When a mutation changes data the query depends on, Vitral re-runs it and pushes the new result
to the connected clients.

```mermaid
flowchart LR
  App[Your app] -->|subscribe and mutate| Vitral
  Vitral -->|SQL| PG[(Your Postgres)]
  PG -->|data changes| Vitral
  Vitral -->|re-run query and push| App
```

By default, live queries re-run only when a Vitral mutation commits. A worker or import job that
writes directly to your tables with raw SQL will not show up for subscribed clients until a later
mutation. To have those writes appear live, call a mutation over the HTTP API. This is the stable
path:

```bash
curl -s https://api.example.com/api/mutation \
  -H "Authorization: Bearer $VITRAL_KEY" -H "Content-Type: application/json" \
  -d '{"path":"addTask","args":{"tenantId":"t1","title":"Imported task"},"format":"json"}'
```

The full request form is in [HTTP API](docs/architecture.md#http-api).

Beta and off by default, and supported only on a Postgres you run yourself (not managed Postgres
services): set `VITRAL_EXTERNAL_WRITES` to the document tables you name (or
`*` for every non-reserved table), and rows of `documents` (the table every scene table lives in)
written outside a mutation (psql, a worker, an import script) also re-run the live queries that read
those tables. Capture uses triggers in the same Postgres; it is not logical replication. A background
task then rebuilds `index_entries`, `search_index` and `vectors` from the current rows, so a
subscriber that reads through an index, a search or a vector can see one stale result before it
converges. It covers rows of `documents` only, not physical tables you created yourself. See
[docs/operations/external-writes.md](docs/operations/external-writes.md).

## Compared to Postgres, Redis and Socket.io

The usual real-time stack is your database, plus Redis (or another pub/sub), plus a WebSocket
layer you write and keep in sync with both. Vitral runs on Postgres and pushes updated
query results to subscribed clients when the data they care about changes. You run one binary
and Postgres — no extra message bus.

## Docs

- Site: [vitral.dev](https://vitral.dev)
- Documentation: [docs.vitral.dev](https://docs.vitral.dev)

In this repo:

- [docs/architecture.md](docs/architecture.md): queries, mutations and actions, authentication,
  tenants and access, clients, the WebSocket protocol and the HTTP API
- [client/auth/README.md](client/auth/README.md): adding built-in auth to a web app, with the refresh
  token in an HttpOnly cookie (apps with a server) or directly from a static SPA
- [docs/self-host.md](docs/self-host.md): running it locally, deploying it, and the operations
  guides in [docs/operations/](docs/operations)
- [docs/operations/external-writes.md](docs/operations/external-writes.md): live queries over rows
  written straight to Postgres (beta, off by default)
- [ui/console-core/README.md](ui/console-core/README.md): the self-host console (data browser, logs,
  env vars, API keys, SQL readers, and metrics)
- [docs/configuration.md](docs/configuration.md): environment variables
- [docs/cli.md](docs/cli.md): the engine's operations CLI (`vitral keys`, `vitral logs`, …)
- [cli/README.md](cli/README.md): the developer CLI (`vitral dev`, `vitral deploy`, `vitral codegen`)
  and installable components (`vitral.config.ts`; [members](components/members/README.md)) and apps
  ([Stripe](apps/stripe/README.md), [OpenAI](apps/openai/README.md), [Resend](apps/resend/README.md))
- [docs/roadmap.md](docs/roadmap.md): what is not there yet

## Community

Join the [Vitral Discord](https://vitral.dev/discord?src=readme) to ask questions, share what you build, and follow releases. For news, follow [@vitraldev on X](https://x.com/vitraldev).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Commits are signed off (DCO); there is no contributor
license agreement.

## Security

To report a security problem, see [SECURITY.md](SECURITY.md).

## License

The engine, `ui/data-browser`, and `ui/console-core` are licensed under the [GNU Affero General Public License v3.0 only](LICENSE).
The client packages (`client/`, `client/auth/`, `client/orgs/`, `ui/auth-ui/`, `cli/`), the members
component (`components/members/`), the Stripe, OpenAI and Resend apps (`apps/stripe/`, `apps/openai/`, `apps/resend/`), and the copy-in typings and
templates under `scenes/` and `templates/` are licensed under the MIT License (see each folder's `LICENSE` and [NOTICE](NOTICE)).
"Vitral" is a trademark of its owner; the license does not grant permission to use it.
