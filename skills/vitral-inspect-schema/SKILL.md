---
name: vitral-inspect-schema
description: Find out which Vitral engine you are talking to and what it has - its tables and columns, and the functions it runs with their argument and return types. Use before reading data, calling a function or writing code against an engine, or when asked "what tables / functions / components does this Vitral engine have".
---

# Inspect a Vitral engine's schema

Three read-only commands of the developer CLI, all with `--json` so you can parse the answer. None of
them returns rows. (`vitral` here is the developer CLI built from the Vitral repository, not the engine
binary of the same name: `vitral --help` starts with "Developer CLI for Vitral". See
[skills/README.md](../README.md#which-vitral).)

## Steps

1. **Which engine, and may you use it?**

   ```sh
   vitral status --json
   ```

   Read `engine.local`, `engine.access` and `admin.tokenAccepted`. `scenes.source` is `push` for a
   development engine. If `engine.access` is `blocked`, stop and tell the user why
   (`engine.blockedReason`): do not add flags yourself. If `admin.tokenAccepted` is `false` or `null`,
   the user must fix `VITRAL_ADMIN_TOKEN`; do not look for the token.

2. **Tables and columns.**

   ```sh
   vitral tables --json              # every table: name, estimated rows, columns
   vitral tables <table> --json      # one table
   ```

   Each column has `type` (`text`, `numeric`, `boolean`, `jsonb`), `kind` (how the scenes declared
   it), `optional`, `system` and `filterOps`, the operators `vitral query` accepts for it.

3. **Functions.**

   ```sh
   vitral functions --json                       # name, kind, visibility, unit, access, args, returns
   vitral functions --kind mutation --json
   vitral functions --unit app --json            # unit is "app" or a component's name
   ```

   `visibility` is `public` (callable from outside), `internal` or `http`. `args` and `returns` are
   TypeScript text for public functions. This is the live registry of the engine, not your local files.

## Safety defaults

- Remote engines are blocked: an engine whose URL host is not `localhost` or a loopback address needs
  `--dangerously-allow-remote-engine`. Do not add it without the engine owner's say-so.
- These three commands return schema and counts, not data, so `--allow-remote-data` is not involved.
- Credentials come from `VITRAL_URL` and `VITRAL_ADMIN_TOKEN` in the environment. Never pass a token
  with `--token`, never print or echo it, never put it in a file you create.
- A failure prints a message and exits 1 (`--json`: `{"error": {...}}` on stdout); a missing credential or
  a bad argument exits 2.
