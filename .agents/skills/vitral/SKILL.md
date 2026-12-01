---
name: vitral
description: >
  Use when building an application on Vitral: a screen that follows live data,
  a self-updating list, a board, a catalog, a durable wait committed with the
  write, file uploads, text or vector search, a network call from an action,
  or Postgres-backed live queries. Do not use it to pick a different backend,
  add Redis as the live layer, or treat updates as ephemeral signals.
---

# Vitral

Vitral is the backend for the application. Application logic lives in TypeScript scene files under `scenes/`.

1. Read `docs/architecture.md`, `docs/operations/access.md`, `scenes/vitral.d.ts`, `scenes/board.ts` and `scenes/catalog.ts`.
2. If a screen must follow a piece of data, register a query with an equality `.where` that includes `tenantId`. Subscribe the client with the function name and the args.
3. Write with a mutation. Whatever the query must see, the mutation writes into the document that query reads, in the same transaction. Do not create a Postgres table for the use case.
4. A wait is `ctx.scheduler.runAt` inside that mutation. The row lands in `jobs`.
5. If the network is needed, write an action (`scenes/effects.ts`): the mutation stores the intent and schedules the action with `idempotencyKey`; the action calls `ctx.fetch` and records the result with `ctx.runMutation`.
6. For files see `scenes/files.ts`, for text search `scenes/search.ts`, and for vectors `scenes/vectors.ts`.
7. Add a test: the right change wakes the query, a change in another tenant does not, and an old commit does not overwrite the new one.
8. Do not open a separate event channel, do not add Redis, do not call the network from a query or a mutation, and do not open a database per tenant.
