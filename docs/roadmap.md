# Roadmap

## Not there yet

- The self-host console (`ui/console-core`) is included. You can also manage a deployment with the `vitral` CLI and the `/admin/*` routes.
- There is no production `vitral deploy`. A production engine loads the scenes of `SCENES_DIR` once,
  at start-up; to publish new scenes you restart it. For **development**, an engine started with
  `VITRAL_SCENES_SOURCE=push` accepts `POST /admin/deploy` and swaps the code without a restart
  (open subscriptions get the new result; see
  [operations/admin.md](operations/admin.md#development-deploy)). The npm developer CLI
  (`@vitral-dev/cli`: `vitral dev`, `vitral deploy`, `vitral codegen`; see
  [cli/README.md](../cli/README.md)) bundles the scenes, lints them for `access`, pushes them on
  every save and writes the types. A safe production deploy (index plan, confirmation, rollback)
  comes later.
- npm packages inside functions are not supported yet. The npm CLI bundles scene files and their
  relative imports into one script; a bare import (`zod`, `node:fs`) fails before the push. The
  engine's own `dir` loader still concatenates the top-level files of `SCENES_DIR` into one global
  scope with no `import`. Source maps for engine errors come with npm packages.
- End-user auth can use the built-in native auth or an OIDC provider (Clerk, Auth0, …): the engine
  verifies the JWT and functions read `ctx.auth.getUserIdentity()`. `tenantId` in the arguments is
  not access control.
- **Experimental (opt-in):** live queries can already pick up raw writes to rows of `documents` when
  you name tables in `VITRAL_EXTERNAL_WRITES` (triggers in the same Postgres, not logical replication).
  See [operations/external-writes.md](operations/external-writes.md). Off by default.
- **Planned:** Pick up external SQL writes automatically (Postgres logical replication / change stream),
  so existing import jobs that write tables with raw SQL show up in live queries without a later mutation.
