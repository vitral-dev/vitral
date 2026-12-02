---
name: vitral-run-function
description: Call a public query or mutation of a Vitral engine by name with JSON arguments and get its result. Use when asked to try a Vitral function, reproduce a call, or run a mutation on a development engine. Mutations change data.
---

# Run a Vitral function

`vitral run` calls one public query or mutation through the engine's HTTP API. (`vitral` is the
developer CLI built from the Vitral repository, not the engine binary; see
[skills/README.md](../README.md#which-vitral).)

## Steps

1. **Find the function and its arguments.**

   ```sh
   vitral functions --visibility public --json
   ```

   Use `name`, `kind` and the `args` / `returns` types. Only `public` queries and mutations can be
   called by `run`. `run` does not call an **action** (it reaches outside the engine): call the mutation
   that schedules it.

2. **Check a server key is available.** `run` needs `VITRAL_KEY` in the environment, a server key
   (`vtk_...`), in addition to `VITRAL_ADMIN_TOKEN`. The engine's `/api` routes do not accept the admin
   token. `vitral keys list --json` shows which keys exist (names, tenant scope, revoked or not; never the
   key). If there is no key, ask the user to create one with the engine's own CLI
   (`vitral keys create <name>`) and export it as `VITRAL_KEY`. Do not search for one, and do not create
   one yourself. The developer CLI has `vitral keys create` and `vitral keys revoke` too, but they exist
   only when the user turned on key management (the `VITRAL_ALLOW_KEY_MANAGEMENT` environment variable
   set to 1 or true, or `--allow-key-management`); without that they fail and the MCP server does not list them. Never turn that on yourself. A created
   key is shown once and revoking cannot be undone, so use them only when the user asks for exactly that,
   and never repeat a key in your answer or save it anywhere.

3. **Call it.**

   ```sh
   vitral run listNotes --args '{"tenantId":"t1"}' --json
   vitral run addNote --args '{"tenantId":"t1","text":"hello"}' --idempotency-key note-2026-12-01-a --json
   ```

   `--args` is a JSON object (default `{}`). For a mutation, `--idempotency-key` (1-128 of
   `A-Z a-z 0-9 _ . : -`) makes a retry safe: the same key with the same arguments does not apply twice.
   Result: `value`, `commit`, `replayed`, `logLines`.

## Safety defaults

- **A mutation changes data.** Run one only when the task asks for it, say which function and arguments
  you are about to run, and prefer a development engine. Prefer a query when reading is enough.
- Remote engines are blocked: an engine whose URL host is not `localhost` or a loopback address needs
  `--dangerously-allow-remote-engine`, and because a result is application data (possibly personal data)
  also `--allow-remote-data`. Never add either on your own: ask the engine's owner.
- Credentials come from `VITRAL_URL`, `VITRAL_ADMIN_TOKEN` and `VITRAL_KEY` in the environment. Never
  pass them on the command line, never print or echo them, never write them to a file.
- Errors exit 1 with the engine's message (a function that throws, `function not registered`, a tenant
  limit); a missing credential or bad `--args` exits 2.
