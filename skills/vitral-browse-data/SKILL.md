---
name: vitral-browse-data
description: Read rows from a table of a Vitral engine, read-only - page through a table or filter, sort and count it. Use when asked to look at the data in a Vitral table, check what a mutation wrote, or find rows matching a condition.
---

# Browse a Vitral table's data

Two read-only commands of the developer CLI. They go through the engine's data browser, which runs
each request in a read-only transaction with bound parameters: there is no SQL and nothing can write.
(`vitral` is the developer CLI built from the Vitral repository, not the engine binary; see
[skills/README.md](../README.md#which-vitral).)

## Steps

1. Look at the columns first, so the filters name real columns and operators:

   ```sh
   vitral tables <table> --json
   ```

2. **Page through a table:**

   ```sh
   vitral data <table> --json                         # first 50 rows
   vitral data <table> --limit 100 --json             # 50, 100, 250 or 500
   vitral data <table> --cursor <nextCursor> --json   # the next page: nextCursor of the last one
   vitral data <table> --columns id,status --json     # only some columns
   vitral data <table> --tenant <tenantId> --json
   ```

3. **Filter, sort, count:**

   ```sh
   vitral query <table> --filter status:eq:open --sort createdAt:desc --json
   vitral query <table> --filter amount:gt:100 --filter deletedAt:is_null --count exact --json
   vitral query <table> --filter 'id:in:["a","b"]' --json
   ```

   `--filter column:op[:value]` can be repeated (all must match). Operators: `eq neq gt gte lt lte in
   contains starts_with is_null not_null is_true is_false`; `in` takes a JSON list; the last four take no
   value. Use the page's `nextCursor` with the same filters and sort. `--count estimate|exact` adds the
   number of matches (an exact count stops at 100000).

   Result: `columns`, `rows` (one object per row; long text is cut and marked
   `{"truncated": true, ...}`, masked cells `{"masked": ...}`), `nextCursor` (null on the last page).

Keep pages small and stop when you have what you need: rows go into your context.

## Safety defaults

- Rows can contain personal data. On an engine that is not on this machine (URL host not `localhost`
  or loopback) these commands are blocked; reading is possible only with **both**
  `--dangerously-allow-remote-engine` and `--allow-remote-data`. Never add either on your own:
  ask the engine's owner.
- Do not copy rows into files, commits or messages unless asked; do not widen the read (more tenants,
  bigger pages, more columns) beyond what the task needs.
- Credentials come from `VITRAL_URL` and `VITRAL_ADMIN_TOKEN` in the environment. Never pass a token
  with `--token`, never print or echo it.
- `vitral query` is not SQL and `vitral data` never writes. To change data use a mutation
  (see vitral-run-function), only when asked.
- Errors exit 1 with the engine's message and code (`unknown_table`, `unknown_column`,
  `operator_not_allowed`, `cursor_mismatch`, ...); bad arguments exit 2.
