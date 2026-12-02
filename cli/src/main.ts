#!/usr/bin/env node
// Entry point of the `vitral` developer CLI (built to dist/vitral.js).
import { main } from "./cli.ts";

const code = await main(process.argv.slice(2), {
  stdout: process.stdout,
  stderr: process.stderr,
  env: process.env,
  cwd: process.cwd(),
  // `vitral env set NAME -` reads the value from it; `vitral mcp start` speaks the protocol on it.
  stdin: process.stdin,
});
// `vitral dev` may still hold a socket or a watcher; the work is done.
process.exit(code);
