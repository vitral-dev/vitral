---
name: vitral-manage-env
description: List, check, set and remove the environment variables a Vitral engine's functions see, with values masked by default. Use when asked whether a Vitral engine has a variable, to set or change one on a development engine, or to remove one.
---

# Manage a Vitral engine's environment variables

Four commands of the developer CLI for the scene environment variables (`process.env` in functions).
(`vitral` is the developer CLI built from the Vitral repository, not the engine binary of the same
name, which has its own `vitral env`; see [skills/README.md](../README.md#which-vitral).)

## Steps

```sh
vitral env list --json                     # names, source (container / table) and last update; never values
vitral env get ACME_API_KEY --json         # the value is MASKED: "••••" and its length
printf %s "$ACME_API_KEY" | vitral env set ACME_API_KEY - --json   # `-` reads the value from standard input
vitral env remove ACME_API_KEY --json      # `vitral env unset` is the same command
```

- **Check before you change.** `env list` says whether a name exists and where it comes from. A
  `container` variable comes from the engine's own environment and cannot be removed here (a `table`
  value set here overrides it).
- **Set a value without putting it on the command line.** `vitral env set NAME VALUE` works, but a
  value in an argument is visible to other users of the machine and lands in shell history. Pipe it
  instead, from where the user keeps it, with `-` as the value: `printf %s "$ACME_API_KEY" | vitral env set ACME_API_KEY -`. Without `-` the command does not read stdin.
  The engine image's own `vitral env set NAME -` stores a literal `-` (it only reads stdin when the value is left out), so check that `vitral --help` starts with "Developer CLI for Vitral" before piping a secret.
  Never invent, generate or look up a secret yourself: use only a value the user gave you for this.
  The command never echoes the value.
- The engine applies a change at once, without a restart. A name starts with a letter and has only
  letters, digits and `_`; a value is at most 8 KiB.
- To confirm a change, run `env list` (or `env get`, which shows only the length). Do not reveal values.

## Safety defaults

- **Values are masked.** `env get` never prints a character of the value. `--reveal-env-values` shows
  it, on a local engine only (it is ignored for any other), and only if the user asked for it.
  Do not repeat a revealed value in your answer unless asked.
- **`set` and `remove` change the engine.** Do them only when asked, name the variable first, and
  prefer a development engine.
- Remote engines are blocked: an engine whose URL host is not `localhost` or a loopback address needs
  `--dangerously-allow-remote-engine` (for `set` and `remove` too). Never add it on your own: ask the
  engine's owner.
- Credentials come from `VITRAL_URL` and `VITRAL_ADMIN_TOKEN` in the environment. Never pass a token
  with `--token`, never print or echo it, never write it to a file.
- Errors exit 1 with the engine's message (`NAME is not set`, a value over the limit); a bad name,
  a missing value or a missing credential exits 2.
