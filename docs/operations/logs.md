# Function logs

`console.log`, `console.info`, `console.warn`, `console.error`, `console.debug` (and `trace`,
`assert`) work in queries, mutations, actions and httpActions, as in queries, mutations, actions and httpActions. The lines do not go to
stdout: they are stored per call in the `function_logs` table and read with the CLI or the admin
API.

```ts
mutation("charge", {
  args: { id: v.id("orders") },
  handler: async (ctx, args) => {
    console.log("charging", args.id, { attempt: 1 });
    // ...
  },
});
```

## What is stored

- One row per line: time, `exec_id` (lines of one call share it), function, kind (`query`,
  `mutation`, `action`, `httpAction`), tenant, level, text and whether the call succeeded.
- A failing query, mutation or subscription also leaves `Uncaught Error: <message>` as an `error`
  line (a rejection by a tenant limit does not, because it is not a function failure). A failing
  httpAction leaves just `<message>`. A failing job leaves the message of each attempt. An internal
  engine error is stored but never sent to the client, which gets `internal error`.
- Calls without `console.*` and without an error write nothing.
- Objects and arrays are written as JSON; an `Error`, with its stack. `console.trace` is stored as
  `debug` (without a stack); a failing `console.assert` writes an `error` line starting with
  `Assertion failed`.
- An action's `runMutation` belongs to the action's execution (same `exec_id`).
- In a mutation retried because of a conflict, only the lines of the attempt that commits remain.
- Subscription re-runs also store their lines.
- Not captured: migration batches and scene top-level code.

## Caps

Per call: 256 lines, 4 KiB per line (cut with `…`), 64 KiB in total. Anything past the cap is
counted and a final `warn` line is written, for example
`44 log lines omitted (per-call cap: 256 lines, 64 KiB)`. The final error line always gets
in. The `log_lines_cut` counter in `/metrics` adds up those lines.

The call never waits for the database. A background writer with its own pool of 2 connections
inserts in batches. If the queue (8192 lines) has no room for all the lines of a call, all of them
are dropped (`logs_dropped`): you never get half an execution. If a batch INSERT fails, those lines
are lost (`logs_write_failed`). In both cases the call is unaffected. On shutdown (SIGTERM) the
engine waits a few seconds (3 s to send plus 3 s for the acknowledgement) for the queue to reach the
database; otherwise stderr says `vitral: not all function logs could be stored`.

## Environment variables in logs

Before leaving the process (table, client or engine log), every line goes through the same filter as
errors. Any `process.env` value of 4 bytes or more is replaced with `[redacted]`. Shorter values are
not masked because they would mask ordinary text. The whole line is masked before the 4 KiB cut, so
a secret that crosses the cut does not leak its beginning either. The error message the caller gets
is the function's: if a scene does `throw new Error(process.env.X)`, that reaches the
client.

## Retention

| variable | default | what it does |
|---|---|---|
| `VITRAL_LOGS` | on | `off`, `0`, `false` or `no` turns capture off: `console.*` does nothing. |
| `VITRAL_LOG_RETENTION_HOURS` | `168` | Deletes lines older than this. `0` counts as 1. Pruning runs at start-up and every 10 min. |
| `VITRAL_LOG_MAX_ROWS` | `1000000` | Row cap. Past it, the oldest rows are deleted. `0` counts as 1. |
| `VITRAL_CLIENT_LOG_LINES` | off | `1` (or `on`, `true`, `yes`) returns the lines to the client (see below). |

## CLI

```sh
vitral logs                                 # last 100
vitral logs --function charge --level warn  # warn and error of one function
vitral logs --tenant acme --since 2h
vitral logs --follow                        # keep printing new lines
vitral logs --json --limit 500
```

Options: `--function`/`-f NAME`, `--tenant`/`-t ID`,
`--level`/`-l debug|log|info|warn|error` (that level and more severe; order
`debug < log < info < warn < error`), `--since`/`-s 30s|30m|2h|7d|RFC3339`, `--limit`/`-n N`
(default 100; a value outside 1–5000 is clamped to that range, a non-number is an error),
`--follow`, `--json`. Note that `-f` is `--function`, not follow. Text output
is `ts LEVEL function kind [tenant] message`, with newlines escaped.

It uses `DATABASE_URL`, like `vitral env`. On a container platform, run it from the container's terminal.

## Admin API

Requires `VITRAL_ADMIN_TOKEN`. See [env.md](env.md).

`GET /admin/logs?function=&tenant=&level=&since=&after=&limit=` returns `{"logs": [...]}`
(`Cache-Control: no-store`). Without `after`, it returns the last `limit` rows (100 by default; a
value outside 1–5000 is clamped) in ascending order; with `after=ID`, the first `limit` rows whose `id` is greater.
`level` includes the more severe levels (an invalid one is 400). Each row has `id`, `ts`
(RFC 3339, ms), `execId`, `function`, `kind`, `tenant`, `level`, `message` and `ok`.

`follow=1` (or `true`, `yes`) answers NDJSON (`application/x-ndjson`): first the last `limit` rows
and then each new line, one per line. It polls every half second until the client disconnects.
While following (here and in `vitral logs --follow`) only rows inserted more than 2 s ago are shown:
with several replicas, a batch with lower ids can commit after one with higher ids, and this way
none is skipped. If a query fails mid-stream, the last line is `{"error":"internal error"}` and the
stream closes (if the first query fails, the reply is an ordinary 500 `{"error":"internal error"}`).

```sh
curl -N -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  "https://api.example.com/admin/logs?function=charge&follow=1"
```

## To the client (`logLines`)

With `VITRAL_CLIENT_LOG_LINES=1`, `/api/query` and `/api/mutation` return `logLines`
(`["[LOG] charging ...", "[WARN] ..."]`), also when the call fails. Over WebSocket, `mutation_ok`
carries `logLines` when there are any; subscription results and WebSocket errors do not. It is meant
for development: leave it off in production, because any client would see the logs of the functions
it calls.

## Cost

Without `console.*`, the per-call cost is creating an empty buffer and checking it at the end.
