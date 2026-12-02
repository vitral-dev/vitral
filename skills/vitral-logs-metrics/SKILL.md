---
name: vitral-logs-metrics
description: Read what a Vitral engine's functions logged (console output and errors, with filters) and the engine's performance metrics. Use to debug a failing query or mutation, check what a call logged, or look at latency and job-queue numbers.
---

# Function logs and engine metrics

Two read-only commands of the developer CLI. (`vitral` is the developer CLI built from the Vitral
repository, not the engine binary; see [skills/README.md](../README.md#which-vitral).)

## Logs

```sh
vitral logs --level error --since 2h --json
vitral logs --function addNote --limit 50 --json
vitral logs --tenant t1 --since 30m --json
vitral logs --after 120 --json            # only lines newer than id 120
```

Flags as in the engine's own `vitral logs`: `--function`, `--tenant`, `--level` (`debug log info warn
error`, this level and above), `--since` (`30m`, `2h`, `7d` or an RFC 3339 time), `--limit` (1-1000,
default 100). To see newer lines call again with `--after <lastId>`. Result: `logs` (each with
`id`, `ts`, `execId`, `function`, `kind`, `tenant`, `level`, `message`, `ok`) and `lastId`. Lines of
one call share `execId`; `ok: false` marks a call that failed.

`vitral logs --follow` (no short flag: `-f` is `--function`) keeps printing new lines until Ctrl-C;
with `--json` it prints one JSON object per line and no `lastId`. It is for a person watching a
terminal. Do not use it as an agent: a command that never ends hangs your turn, and the MCP `logs`
tool refuses `follow: true` on purpose. Poll with `--after <lastId>` (or the tool's `after`) instead.

Start from `--level error --since 1h`, then narrow by `--function` and widen the level.

## Metrics

```sh
vitral metrics --json
```

Latency histograms (database connection wait, isolate wait, commit lock, commit-to-subscriber) with
count, mean and p50/p90/p99 in milliseconds, per path (`client`, `fanout`, `job`), and the job queue
(`jobs_pending`, `jobs_due`, `jobs_running`, `oldest_due_job_ms`). It needs `VITRAL_METRICS_TOKEN`,
the engine's metrics token, which is **not** the admin token. Without it the command says so and
exits 2; if the engine has no `VITRAL_METRICS_TOKEN` set, `/metrics` does not exist there. It only
reads: it never resets the counters.

## Safety defaults

- Log lines are written by the application and can contain personal data. On an engine that is not
  on this machine (URL host not `localhost` or loopback) `logs` is blocked; it needs **both**
  `--dangerously-allow-remote-engine` and `--allow-remote-data`. `metrics` needs only the first.
  Never add either on your own: ask the engine's owner.
- The engine removes environment values from log lines before storing them. If you still see
  something that looks like a secret in a log, do not repeat it in your answer: say which function
  and line id it came from.
- Credentials come from `VITRAL_URL`, `VITRAL_ADMIN_TOKEN` and `VITRAL_METRICS_TOKEN` in the
  environment. Never pass them on the command line, never print or echo them.
- Errors exit 1 with the engine's message; a missing credential or a bad flag exits 2.
