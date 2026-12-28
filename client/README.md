# `@vitral-dev/client` (`client/`)

The TypeScript client of the Vitral engine. Licensed under MIT.

| Import | What |
|---|---|
| `@vitral-dev/client` | `VitralClient` (browser, WebSocket), `makeApi`, `PaginatedQuery` |
| `@vitral-dev/client/react` | `VitralProvider`, `useQuery`, `useMutation`, `usePaginatedQuery`, `useVitralAuth`, `<Authenticated>`, `<Unauthenticated>`, `<AuthLoading>` |
| `@vitral-dev/client/http` | `VitralHttpClient`, `VitralHttpError` (server side only) |

No dependencies. React is an optional peer (only for `./react`). Usage and the protocol:
[docs/architecture.md](../docs/architecture.md#clients). To sign users in with Vitral's built-in auth, see
[`@vitral-dev/auth`](auth/README.md).

Inside this repo the sources are consumed directly. `scripts/sdk/pack.sh` builds `dist/` (ESM and
`.d.ts`) and checks the tarball from outside the repo; see [scripts/sdk/README.md](../scripts/sdk/README.md).

`bun test` here also runs the orgs component tests (`client/orgs/test/component*.test.ts`), which
import the CLI's sources: install `cli/` first with `(cd cli && bun install --frozen-lockfile)`.
